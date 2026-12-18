//! Range-scan (`find` / `find_live_items` / `find_with_skip`) implementation for `PersistenceDataCache`.

use super::{
    InnerState, LiveStorageItem, PersistenceDataCache, SeekDirection, StorageItem, StorageKey,
    TrackState, key_matches_prefix, live_storage_item, overlay_item, visible_trackable_item,
};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

impl PersistenceDataCache {
    /// Finds items by key prefix.
    pub fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.find_inner(key_prefix, direction, true)
    }

    pub(in super::super) fn find_unobserved(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.find_inner(key_prefix, direction, false)
    }

    /// Finds items by key prefix, returning live cells for tracked dictionary entries
    /// so subsequent updates before deletion remain visible (C# `DataCache.Seek` parity).
    pub fn find_live_items(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, LiveStorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(|k| k.as_bytes().into_owned());

        if self.store_find.is_some() || self.commit_parent.is_some() {
            let overlays = {
                let mut state = self.shared.inner.write();
                let InnerState {
                    dictionary,
                    live_cells,
                    ..
                } = &mut *state;
                let mut overlays: Vec<(StorageKey, Option<LiveStorageItem>)> = Vec::new();
                for (key, trackable) in dictionary.iter() {
                    if !key_matches_prefix(key, prefix_bytes.as_deref()) {
                        continue;
                    }
                    let entry = match trackable.state {
                        TrackState::Added | TrackState::Changed | TrackState::None => {
                            let cell = live_cells
                                .entry(key.clone())
                                .or_insert_with(|| live_storage_item(trackable.item.clone()))
                                .clone();
                            Some(cell)
                        }
                        TrackState::Deleted | TrackState::NotFound => None,
                    };
                    overlays.push((key.clone(), entry));
                }
                overlays
            };

            let store_rows = if let Some(store_find) = &self.store_find {
                store_find(key_prefix, direction)
            } else if let Some(ref parent) = self.commit_parent {
                parent.find_unobserved(key_prefix, direction).collect()
            } else {
                Vec::new()
            };
            if overlays.is_empty() {
                let rows: Vec<_> = store_rows
                    .into_iter()
                    .filter(|(key, _)| key_matches_prefix(key, prefix_bytes.as_deref()))
                    .map(|(key, item)| (key, live_storage_item(item)))
                    .collect();
                if self.has_access_observer.load(Ordering::Relaxed) {
                    self.notify_observed_find(key_prefix, &rows);
                }
                return Box::new(rows.into_iter());
            }

            return self.merge_store_rows(
                store_rows,
                overlays,
                prefix_bytes.as_deref(),
                key_prefix,
                direction,
                true,
                live_storage_item,
            );
        }

        let mut entries: Vec<(StorageKey, LiveStorageItem)> = {
            let mut state = self.shared.inner.write();
            let InnerState {
                dictionary,
                live_cells,
                ..
            } = &mut *state;
            dictionary
                .iter()
                .filter(|(key, _)| key_matches_prefix(key, prefix_bytes.as_deref()))
                .filter_map(|(key, trackable)| {
                    if matches!(trackable.state, TrackState::Deleted | TrackState::NotFound) {
                        return None;
                    }
                    let cell = live_cells
                        .entry(key.clone())
                        .or_insert_with(|| live_storage_item(trackable.item.clone()))
                        .clone();
                    Some((key.clone(), cell))
                })
                .collect()
        };

        if prefix_bytes.as_deref().is_none_or(|p| p.len() < 4) {
            entries.sort_unstable_by(|(a, _), (b, _)| a.compare_serialized(b));
        } else {
            entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        }

        let result: Vec<_> = match direction {
            SeekDirection::Forward => entries,
            SeekDirection::Backward => entries.into_iter().rev().collect(),
        };
        self.notify_observed_find(key_prefix, &result);
        Box::new(result.into_iter())
    }

    fn merge_store_rows<'a, V: 'a>(
        &'a self,
        store_rows: Vec<(StorageKey, StorageItem)>,
        mut overlays: Vec<(StorageKey, Option<V>)>,
        prefix_bytes: Option<&[u8]>,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
        observed: bool,
        mut wrap_store: impl FnMut(StorageItem) -> V,
    ) -> Box<dyn Iterator<Item = (StorageKey, V)> + 'a> {
        let store_sorted = store_rows.windows(2).all(|pair| match direction {
            SeekDirection::Forward => pair[0].0.compare_serialized(&pair[1].0).is_le(),
            SeekDirection::Backward => pair[0].0.compare_serialized(&pair[1].0).is_ge(),
        });

        if store_sorted {
            match direction {
                SeekDirection::Forward => {
                    overlays.sort_unstable_by(|a, b| a.0.compare_serialized(&b.0));
                }
                SeekDirection::Backward => {
                    overlays.sort_unstable_by(|a, b| b.0.compare_serialized(&a.0));
                }
            }
            let mut merged = Vec::with_capacity(store_rows.len() + overlays.len());
            let mut store_iter = store_rows
                .into_iter()
                .filter(|(key, _)| key_matches_prefix(key, prefix_bytes))
                .peekable();
            let mut overlay_iter = overlays.into_iter().peekable();

            while let (Some((sk, _)), Some((ok, _))) = (store_iter.peek(), overlay_iter.peek()) {
                let ord = match direction {
                    SeekDirection::Forward => sk.compare_serialized(ok),
                    SeekDirection::Backward => ok.compare_serialized(sk),
                };
                match ord {
                    std::cmp::Ordering::Less => {
                        if let Some((key, item)) = store_iter.next() {
                            merged.push((key, wrap_store(item)));
                        }
                    }
                    std::cmp::Ordering::Greater => {
                        if let Some((key, item_opt)) = overlay_iter.next()
                            && let Some(item) = item_opt
                        {
                            merged.push((key, item));
                        }
                    }
                    std::cmp::Ordering::Equal => {
                        if let Some((key, item_opt)) = overlay_iter.next() {
                            while store_iter.peek().is_some_and(|(next_sk, _)| {
                                next_sk.compare_serialized(&key) == std::cmp::Ordering::Equal
                            }) {
                                store_iter.next();
                            }
                            if let Some(item) = item_opt {
                                merged.push((key, item));
                            }
                        }
                    }
                }
            }

            merged.extend(store_iter.map(|(key, item)| (key, wrap_store(item))));
            for (key, item_opt) in overlay_iter {
                if let Some(item) = item_opt {
                    merged.push((key, item));
                }
            }
            if observed {
                self.notify_observed_find(key_prefix, &merged);
            }
            return Box::new(merged.into_iter());
        }

        let mut merged = BTreeMap::new();
        for (key, item) in store_rows {
            if key_matches_prefix(&key, prefix_bytes) {
                merged.insert(key, wrap_store(item));
            }
        }

        for (key, item) in overlays {
            match item {
                Some(item) => {
                    merged.insert(key, item);
                }
                None => {
                    merged.remove(&key);
                }
            }
        }

        let result: Vec<_> = if prefix_bytes.is_none_or(|p| p.len() < 4) {
            let mut entries: Vec<_> = merged.into_iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.compare_serialized(b));
            match direction {
                SeekDirection::Forward => entries,
                SeekDirection::Backward => entries.into_iter().rev().collect(),
            }
        } else {
            match direction {
                SeekDirection::Forward => merged.into_iter().collect(),
                SeekDirection::Backward => merged.into_iter().rev().collect(),
            }
        };
        if observed {
            self.notify_observed_find(key_prefix, &result);
        }
        Box::new(result.into_iter())
    }

    fn find_inner(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
        observed: bool,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(|k| k.as_bytes().into_owned());

        if self.store_find.is_some() || self.commit_parent.is_some() {
            let skip_dictionary_scan = !self.shared.dictionary_non_empty.load(Ordering::Acquire)
                || key_prefix
                    .and_then(|prefix| Self::native_contract_bit(prefix.id))
                    .is_some_and(|bit| {
                        (self
                            .shared
                            .pending_native_writes_mask
                            .load(Ordering::Acquire)
                            & bit)
                            == 0
                    });
            let overlays = if skip_dictionary_scan {
                Vec::new()
            } else {
                let state = self.shared.inner.read();
                let mut overlays: Vec<(StorageKey, Option<StorageItem>)> = Vec::new();
                for (key, trackable) in &state.dictionary {
                    let Some(item) = overlay_item(trackable) else {
                        continue;
                    };
                    if !key_matches_prefix(key, prefix_bytes.as_deref()) {
                        continue;
                    }
                    overlays.push((key.clone(), item));
                }
                overlays
            };

            if overlays.is_empty() {
                let prefix_bytes = prefix_bytes.clone();
                if let Some(store_find) = &self.store_find {
                    if observed && self.has_access_observer.load(Ordering::Relaxed) {
                        let rows: Vec<_> = store_find(key_prefix, direction)
                            .into_iter()
                            .filter(|(key, _)| key_matches_prefix(key, prefix_bytes.as_deref()))
                            .collect();
                        self.notify_observed_find(key_prefix, &rows);
                        return Box::new(rows.into_iter());
                    }
                    return Box::new(
                        store_find(key_prefix, direction)
                            .into_iter()
                            .filter(move |(key, _)| {
                                key_matches_prefix(key, prefix_bytes.as_deref())
                            }),
                    );
                } else if let Some(ref parent) = self.commit_parent {
                    if observed && self.has_access_observer.load(Ordering::Relaxed) {
                        let rows: Vec<_> = parent.find_unobserved(key_prefix, direction).collect();
                        self.notify_observed_find(key_prefix, &rows);
                        return Box::new(rows.into_iter());
                    }
                    return parent.find_unobserved(key_prefix, direction);
                }
            }

            let store_rows = if let Some(store_find) = &self.store_find {
                store_find(key_prefix, direction)
            } else if let Some(ref parent) = self.commit_parent {
                parent.find_unobserved(key_prefix, direction).collect()
            } else {
                Vec::new()
            };
            return self.merge_store_rows(
                store_rows,
                overlays,
                prefix_bytes.as_deref(),
                key_prefix,
                direction,
                observed,
                |item| item,
            );
        }

        let mut entries: Vec<(StorageKey, StorageItem)> = {
            let state = self.shared.inner.read();
            state
                .dictionary
                .iter()
                .filter(|(key, _)| key_matches_prefix(key, prefix_bytes.as_deref()))
                .filter_map(|(key, trackable)| {
                    visible_trackable_item(trackable).map(|item| (key.clone(), item))
                })
                .collect()
        };

        // Unprefixed and short-prefix (< 4B) scans must follow C# byte order like the merged path.
        if prefix_bytes.as_deref().is_none_or(|p| p.len() < 4) {
            entries.sort_unstable_by(|(a, _), (b, _)| a.compare_serialized(b));
        } else {
            entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        }

        let result: Vec<_> = match direction {
            SeekDirection::Forward => entries,
            SeekDirection::Backward => entries.into_iter().rev().collect(),
        };
        if observed {
            self.notify_observed_find(key_prefix, &result);
        }
        Box::new(result.into_iter())
    }

    /// Finds items by key prefix, skipping the first `skip` entries in seek
    /// order (C# v3.11.2 `DataCache.Find(keyPrefix, direction, skip)`).
    pub fn find_with_skip(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
        skip: usize,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        Box::new(self.find(key_prefix, direction).skip(skip))
    }
}
