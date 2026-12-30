//! Range-scan (`find` / `find_live_items` / `find_with_skip`) implementation for `PersistenceDataCache`.

use super::{
    InnerState, LiveStorageItem, OverlayStorageItem, PersistenceDataCache, SeekDirection,
    StorageItem, StorageKey, TrackState, key_matches_prefix, key_matches_storage_prefix,
    live_storage_item, overlay_item, visible_trackable_item,
};
use smallvec::SmallVec;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

impl InnerState {
    /// Iterate readable raw entries in commit order. The ledger uses the
    /// same buffers for commit-only entries, which must stay out of scans.
    pub(super) fn raw_state_rows<'a>(
        &'a self,
        prefix: Option<&'a [u8]>,
    ) -> Option<impl Iterator<Item = (&'a [u8], &'a [u8])>> {
        const ID: [u8; 4] = i32::MIN.to_le_bytes();
        if self.bulk_raw_writes.is_empty()
            && self.owned_raw_writes.is_empty()
            && self.singleton_raw_writes.is_empty()
        {
            return None;
        }
        let prefix = prefix.unwrap_or_default();
        let filter = if ID.starts_with(prefix) {
            &ID[..]
        } else if prefix.starts_with(&ID) {
            prefix
        } else {
            return None;
        };
        let owned = self
            .owned_raw_writes
            .iter()
            .chain(&self.singleton_raw_writes)
            .map(|(k, v)| (k.as_slice(), v.as_slice()));
        Some(
            self.bulk_raw_writes
                .iter()
                .chain(owned)
                .filter(move |(k, _)| k.starts_with(filter)),
        )
    }

    fn merge_raw_state_rows<V>(
        &self,
        prefix: Option<&[u8]>,
        rows: &mut Vec<(StorageKey, V)>,
        wrap: impl Fn(StorageItem) -> V,
    ) {
        let Some(raw) = self.raw_state_rows(prefix) else {
            return;
        };
        let latest: hashbrown::HashMap<_, _> = raw.collect();
        if !latest.is_empty() {
            rows.retain(|(key, _)| !key.with_serialized_bytes(|bytes| latest.contains_key(bytes)));
            rows.extend(latest.into_iter().map(|(key, value)| {
                (
                    StorageKey::from_bytes(key),
                    wrap(StorageItem::from_slice(value)),
                )
            }));
        }
    }
}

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
        self.refresh_if_store_changed();
        let prefix_bytes = key_prefix.map(|k| k.as_bytes().into_owned());

        if self.has_backing_find() || self.commit_parent.is_some() {
            let has_raw = (self
                .shared
                .singleton_raw_prefix_mask
                .load(Ordering::Acquire)
                | self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire))
                != 0;
            let dict_non_empty = self.shared.dictionary_non_empty.load(Ordering::Acquire);
            let overlays = if !has_raw && !dict_non_empty {
                Vec::new()
            } else {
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
                state.merge_raw_state_rows(prefix_bytes.as_deref(), &mut overlays, |v| {
                    Some(live_storage_item(v))
                });
                overlays
            };

            let store_rows = if let Some(rows) = self.backing_find(key_prefix, direction) {
                rows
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
            let mut entries = dictionary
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
                .collect();
            state.merge_raw_state_rows(prefix_bytes.as_deref(), &mut entries, live_storage_item);
            entries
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
        self.refresh_if_store_changed();
        let prefix_bytes = key_prefix.map(|k| k.as_bytes().into_owned());

        if self.has_backing_find() || self.commit_parent.is_some() {
            // Load raw masks before dictionary flags (reversing commit_writable's Release order).
            let raw_may_match = key_prefix
                .is_none_or(|prefix| prefix.is_short_raw() || prefix.id == i32::MIN)
                && (self
                    .shared
                    .singleton_raw_prefix_mask
                    .load(Ordering::Acquire)
                    | self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire))
                    != 0;
            let skip_dictionary_scan = !self.shared.dictionary_non_empty.load(Ordering::Acquire)
                || key_prefix
                    .and_then(|prefix| Self::native_contract_bit(prefix.id))
                    .is_some_and(|bit| {
                        self.own_pending_native_writes_mask() & bit == 0
                            && self.shared.overlay_mirrors_mask.load(Ordering::Acquire)
                                & u64::from(bit)
                                == 0
                    });
            let overlays = if skip_dictionary_scan && !raw_may_match {
                Vec::new()
            } else {
                let state = self.shared.inner.read();
                let mirrors = self.shared.overlay_mirrors_mask.load(Ordering::Relaxed);
                let mut overlays: Vec<(StorageKey, Option<StorageItem>)> = Vec::new();
                for (key, trackable) in &state.dictionary {
                    let Some(item) = overlay_item(key, trackable, mirrors) else {
                        continue;
                    };
                    if !key_matches_prefix(key, prefix_bytes.as_deref()) {
                        continue;
                    }
                    overlays.push((key.clone(), item));
                }
                state.merge_raw_state_rows(prefix_bytes.as_deref(), &mut overlays, Some);
                overlays
            };

            if overlays.is_empty() {
                let prefix_bytes = prefix_bytes.clone();
                if self.has_backing_find() {
                    if let Some(store_rows) = self.backing_find(key_prefix, direction) {
                        if observed && self.has_access_observer.load(Ordering::Relaxed) {
                            let rows: Vec<_> = store_rows
                                .into_iter()
                                .filter(|(key, _)| key_matches_prefix(key, prefix_bytes.as_deref()))
                                .collect();
                            self.notify_observed_find(key_prefix, &rows);
                            return Box::new(rows.into_iter());
                        }
                        return Box::new(store_rows.into_iter().filter(move |(key, _)| {
                            key_matches_prefix(key, prefix_bytes.as_deref())
                        }));
                    }
                } else if let Some(ref parent) = self.commit_parent {
                    if observed && self.has_access_observer.load(Ordering::Relaxed) {
                        let rows: Vec<_> = parent.find_unobserved(key_prefix, direction).collect();
                        self.notify_observed_find(key_prefix, &rows);
                        return Box::new(rows.into_iter());
                    }
                    return parent.find_unobserved(key_prefix, direction);
                }
            }

            let store_rows = if let Some(rows) = self.backing_find(key_prefix, direction) {
                rows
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
            let mut entries = state
                .dictionary
                .iter()
                .filter(|(key, _)| key_matches_prefix(key, prefix_bytes.as_deref()))
                .filter_map(|(key, trackable)| {
                    visible_trackable_item(trackable).map(|item| (key.clone(), item))
                })
                .collect();
            state.merge_raw_state_rows(prefix_bytes.as_deref(), &mut entries, |item| item);
            entries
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

    /// Returns `true` when this cache (or the root backing cache reachable via its
    /// `commit_parent` overlay chain) supports bounded `seek_limited` streaming.
    #[inline]
    pub fn can_stream_paged_seek(&self) -> bool {
        let mut cur = self;
        loop {
            if cur.has_backing_seek() {
                return true;
            }
            match cur.commit_parent.as_deref() {
                Some(parent) => cur = parent,
                None => return false,
            }
        }
    }

    /// Captures Seek-time dirty/tracked overlay cells matching `key_prefix` (and optional
    /// inclusive `start_inclusive` bound) across the entire `commit_parent` overlay chain
    /// (outermost parent first, innermost child overriding), sorted in `direction` order.
    ///
    /// Preserves C# `DataCache.Seek` live-cell semantics while streaming backing-store
    /// rows page-by-page without materializing the full prefix:
    /// - `Added` / `Changed` / `None` bind the innermost layer's `LiveStorageItem`.
    /// - `Deleted` inserts a `None` tombstone masking ancestor layers and backing store.
    /// - `NotFound` never masks ancestor layers or backing store.
    /// - Unflushed `bulk_raw_writes`, `owned_raw_writes`, and `singleton_raw_writes` are
    ///   merged in exact write-side commit-precedence order
    ///   (`dictionary` < `bulk` < `owned` < `singleton`).
    pub fn capture_live_overlay_snapshot(
        &self,
        key_prefix: Option<&StorageKey>,
        start_inclusive: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Vec<(StorageKey, Option<OverlayStorageItem>)> {
        let matches_filters = |key: &StorageKey| -> bool {
            if !key_matches_storage_prefix(key, key_prefix) {
                return false;
            }
            if let Some(start) = start_inclusive {
                let in_bound = match direction {
                    SeekDirection::Forward => {
                        key.compare_serialized(start) != std::cmp::Ordering::Less
                    }
                    SeekDirection::Backward => {
                        key.compare_serialized(start) != std::cmp::Ordering::Greater
                    }
                };
                if !in_bound {
                    return false;
                }
            }
            true
        };

        let mut layers: SmallVec<[&PersistenceDataCache; 4]> = SmallVec::new();
        let mut cur = Some(self);
        while let Some(layer) = cur {
            layers.push(layer);
            cur = layer.commit_parent.as_deref();
        }

        let raw_prefix_bytes = key_prefix.map(|prefix| prefix.as_bytes());
        let raw_matches_prefix = |raw_k: &[u8]| -> bool {
            match raw_prefix_bytes.as_deref() {
                None => true,
                Some(p) => raw_k.starts_with(p),
            }
        };
        let raw_arenas_may_match = match key_prefix {
            None => true,
            Some(prefix) => prefix.is_short_raw() || prefix.id == -4 || prefix.id == i32::MIN,
        };
        let mut collected: Vec<(StorageKey, usize, u64, Option<OverlayStorageItem>)> = Vec::new();
        let mut seq = 0u64;
        // Traverse innermost-first so a concurrent `merge_from_child` cannot drop
        // entries between reading the parent and reading the child.
        for (depth, layer) in layers.into_iter().enumerate() {
            layer.refresh_if_store_changed();
            // Load raw masks before dictionary_non_empty (reversing commit_writable's Release order).
            let layer_has_raw = raw_arenas_may_match
                && ((layer
                    .shared
                    .singleton_raw_prefix_mask
                    .load(Ordering::Acquire)
                    | layer.shared.bulk_raw_prefix_mask.load(Ordering::Acquire))
                    != 0);
            let layer_has_dict = layer.shared.dictionary_non_empty.load(Ordering::Acquire);
            if !layer_has_dict && !layer_has_raw {
                continue;
            }
            // C# `ClonedCache.SeekInternal` wraps ancestor entries with `value.Clone()`.
            // Only `self` exposes live mutable cells; ancestors take shared read locks
            // (preventing root-cache write contention under Block-STM) and return owned clones.
            let is_self = std::ptr::eq(layer, self);
            if is_self {
                let state = layer.shared.inner.read();
                let needs_write = state.dictionary.iter().any(|(key, trackable)| {
                    matches!(
                        trackable.state,
                        TrackState::Added | TrackState::Changed | TrackState::None
                    ) && matches_filters(key)
                        && !state.live_cells.contains_key(key)
                });
                if !needs_write {
                    let layer_mirrors = layer.shared.overlay_mirrors_mask.load(Ordering::Relaxed);
                    if !state.dictionary.is_empty() {
                        for (key, trackable) in &state.dictionary {
                            if !matches_filters(key) {
                                continue;
                            }
                            match trackable.state {
                                TrackState::Added | TrackState::Changed | TrackState::None => {
                                    let cell = state
                                        .live_cells
                                        .get(key)
                                        .expect("checked live_cells above")
                                        .clone();
                                    collected.push((
                                        key.clone(),
                                        depth,
                                        seq,
                                        Some(OverlayStorageItem::Live(cell)),
                                    ));
                                    seq += 1;
                                }
                                TrackState::Deleted => {
                                    collected.push((key.clone(), depth, seq, None));
                                    seq += 1;
                                }
                                TrackState::NotFound => {
                                    if layer_mirrors & Self::overlay_mirror_bit(key.id) != 0 {
                                        collected.push((key.clone(), depth, seq, None));
                                        seq += 1;
                                    }
                                }
                            }
                        }
                    }
                    if raw_arenas_may_match {
                        for (raw_k, raw_v) in state.bulk_raw_writes.iter() {
                            if !raw_matches_prefix(raw_k) {
                                continue;
                            }
                            let sk = StorageKey::from_bytes(raw_k);
                            if matches_filters(&sk) {
                                collected.push((
                                    sk,
                                    depth,
                                    seq,
                                    Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                                ));
                                seq += 1;
                            }
                        }
                        for (raw_k, raw_v) in &state.owned_raw_writes {
                            if !raw_matches_prefix(raw_k) {
                                continue;
                            }
                            let sk = StorageKey::from_bytes(raw_k);
                            if matches_filters(&sk) {
                                collected.push((
                                    sk,
                                    depth,
                                    seq,
                                    Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                                ));
                                seq += 1;
                            }
                        }
                        for (raw_k, raw_v) in &state.singleton_raw_writes {
                            if !raw_matches_prefix(raw_k) {
                                continue;
                            }
                            let sk = StorageKey::from_bytes(raw_k);
                            if matches_filters(&sk) {
                                collected.push((
                                    sk,
                                    depth,
                                    seq,
                                    Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                                ));
                                seq += 1;
                            }
                        }
                    }
                    continue;
                }
                drop(state);
                let mut state = layer.shared.inner.write();
                let layer_mirrors = layer.shared.overlay_mirrors_mask.load(Ordering::Relaxed);
                let InnerState {
                    dictionary,
                    live_cells,
                    bulk_raw_writes,
                    owned_raw_writes,
                    singleton_raw_writes,
                    ..
                } = &mut *state;
                // Match commit-side precedence (`commit.rs` / `construct.rs`):
                // `dictionary` < `bulk_raw_writes` < `owned_raw_writes` < `singleton_raw_writes`.
                if !dictionary.is_empty() {
                    for (key, trackable) in dictionary.iter() {
                        if !matches_filters(key) {
                            continue;
                        }
                        match trackable.state {
                            TrackState::Added | TrackState::Changed | TrackState::None => {
                                let cell = live_cells
                                    .entry(key.clone())
                                    .or_insert_with(|| live_storage_item(trackable.item.clone()))
                                    .clone();
                                collected.push((
                                    key.clone(),
                                    depth,
                                    seq,
                                    Some(OverlayStorageItem::Live(cell)),
                                ));
                                seq += 1;
                            }
                            TrackState::Deleted => {
                                collected.push((key.clone(), depth, seq, None));
                                seq += 1;
                            }
                            TrackState::NotFound => {
                                if layer_mirrors & Self::overlay_mirror_bit(key.id) != 0 {
                                    collected.push((key.clone(), depth, seq, None));
                                    seq += 1;
                                }
                            }
                        }
                    }
                }
                if raw_arenas_may_match {
                    for (raw_k, raw_v) in bulk_raw_writes.iter() {
                        if !raw_matches_prefix(raw_k) {
                            continue;
                        }
                        let sk = StorageKey::from_bytes(raw_k);
                        if matches_filters(&sk) {
                            collected.push((
                                sk,
                                depth,
                                seq,
                                Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                            ));
                            seq += 1;
                        }
                    }
                    for (raw_k, raw_v) in owned_raw_writes.iter() {
                        if !raw_matches_prefix(raw_k) {
                            continue;
                        }
                        let sk = StorageKey::from_bytes(raw_k);
                        if matches_filters(&sk) {
                            collected.push((
                                sk,
                                depth,
                                seq,
                                Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                            ));
                            seq += 1;
                        }
                    }
                    for (raw_k, raw_v) in singleton_raw_writes.iter() {
                        if !raw_matches_prefix(raw_k) {
                            continue;
                        }
                        let sk = StorageKey::from_bytes(raw_k);
                        if matches_filters(&sk) {
                            collected.push((
                                sk,
                                depth,
                                seq,
                                Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                            ));
                            seq += 1;
                        }
                    }
                }
            } else {
                let state = layer.shared.inner.read();
                let layer_mirrors = layer.shared.overlay_mirrors_mask.load(Ordering::Relaxed);
                if !state.dictionary.is_empty() {
                    for (key, trackable) in &state.dictionary {
                        if !matches_filters(key) {
                            continue;
                        }
                        match trackable.state {
                            TrackState::Added | TrackState::Changed | TrackState::None => {
                                collected.push((
                                    key.clone(),
                                    depth,
                                    seq,
                                    Some(OverlayStorageItem::Owned(trackable.item.clone())),
                                ));
                                seq += 1;
                            }
                            TrackState::Deleted => {
                                collected.push((key.clone(), depth, seq, None));
                                seq += 1;
                            }
                            TrackState::NotFound => {
                                if layer_mirrors & Self::overlay_mirror_bit(key.id) != 0 {
                                    collected.push((key.clone(), depth, seq, None));
                                    seq += 1;
                                }
                            }
                        }
                    }
                }
                if raw_arenas_may_match {
                    for (raw_k, raw_v) in state.bulk_raw_writes.iter() {
                        if !raw_matches_prefix(raw_k) {
                            continue;
                        }
                        let sk = StorageKey::from_bytes(raw_k);
                        if matches_filters(&sk) {
                            collected.push((
                                sk,
                                depth,
                                seq,
                                Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                            ));
                            seq += 1;
                        }
                    }
                    for (raw_k, raw_v) in &state.owned_raw_writes {
                        if !raw_matches_prefix(raw_k) {
                            continue;
                        }
                        let sk = StorageKey::from_bytes(raw_k);
                        if matches_filters(&sk) {
                            collected.push((
                                sk,
                                depth,
                                seq,
                                Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                            ));
                            seq += 1;
                        }
                    }
                    for (raw_k, raw_v) in &state.singleton_raw_writes {
                        if !raw_matches_prefix(raw_k) {
                            continue;
                        }
                        let sk = StorageKey::from_bytes(raw_k);
                        if matches_filters(&sk) {
                            collected.push((
                                sk,
                                depth,
                                seq,
                                Some(OverlayStorageItem::Owned(StorageItem::from_slice(raw_v))),
                            ));
                            seq += 1;
                        }
                    }
                }
            }
        }

        if collected.is_empty() {
            return Vec::new();
        }
        if collected.len() == 1 {
            let (k, _, _, v) = collected.pop().expect("len == 1");
            return vec![(k, v)];
        }

        match direction {
            SeekDirection::Forward => {
                collected.sort_unstable_by(|a, b| {
                    a.0.compare_serialized(&b.0)
                        .then_with(|| b.1.cmp(&a.1))
                        .then_with(|| a.2.cmp(&b.2))
                });
            }
            SeekDirection::Backward => {
                collected.sort_unstable_by(|a, b| {
                    b.0.compare_serialized(&a.0)
                        .then_with(|| b.1.cmp(&a.1))
                        .then_with(|| a.2.cmp(&b.2))
                });
            }
        }

        let mut overlays: Vec<(StorageKey, Option<OverlayStorageItem>)> =
            Vec::with_capacity(collected.len());
        let mut iter = collected.into_iter();
        let (mut cur_k, _, _, mut cur_v) = iter.next().expect("non-empty");
        for (k, _, _, v) in iter {
            if k == cur_k {
                cur_v = v;
            } else {
                overlays.push((cur_k, cur_v));
                cur_k = k;
                cur_v = v;
            }
        }
        overlays.push((cur_k, cur_v));
        overlays
    }

    /// Fetches up to `limit` raw backing-store rows matching `key_prefix` from the
    /// nearest seek-capable cache along the `commit_parent` chain, starting either
    /// strictly after/before `start_exclusive` or inclusively at `start_inclusive` (via a
    /// single `O(log N)` point lookup plus bounded `seek_limited`). Notifies any
    /// `access_observer` registered on layers along the traversed chain.
    pub fn fetch_backing_page(
        &self,
        key_prefix: Option<&StorageKey>,
        start_inclusive: Option<&StorageKey>,
        start_exclusive: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Option<Vec<(StorageKey, StorageItem)>> {
        if limit == 0 {
            return None;
        }
        let mut backing_owner = self;
        let mut observed_layers: SmallVec<[&PersistenceDataCache; 2]> = SmallVec::new();
        loop {
            if backing_owner.has_access_observer.load(Ordering::Relaxed) {
                observed_layers.push(backing_owner);
            }
            if backing_owner.has_backing_seek() {
                break;
            }
            backing_owner = backing_owner.commit_parent.as_deref()?;
        }

        let rows = if let Some(exclusive) = start_exclusive {
            let mut rows =
                backing_owner.backing_seek(key_prefix, Some(exclusive), direction, limit)?;
            rows.retain(|(k, _)| key_matches_storage_prefix(k, key_prefix));
            rows
        } else if let Some(inclusive) = start_inclusive {
            let mut rows = Vec::with_capacity(limit.min(64));
            if key_matches_storage_prefix(inclusive, key_prefix)
                && let Some(exact) = backing_owner.backing_get(inclusive)
            {
                rows.push((inclusive.clone(), exact));
            }
            let remaining = limit.saturating_sub(rows.len());
            if remaining > 0 {
                rows.extend(
                    backing_owner
                        .backing_seek(key_prefix, Some(inclusive), direction, remaining)?
                        .into_iter()
                        .filter(|(k, _)| key_matches_storage_prefix(k, key_prefix)),
                );
            }
            rows
        } else {
            let mut rows = backing_owner.backing_seek(key_prefix, None, direction, limit)?;
            rows.retain(|(k, _)| key_matches_storage_prefix(k, key_prefix));
            rows
        };
        if !observed_layers.is_empty() {
            for layer in observed_layers {
                layer.notify_observed_find(key_prefix, &rows);
            }
        }
        Some(rows)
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

    /// Scans all live plain contract storage entries in ascending serialized key
    /// order, excluding `LedgerContract` (`-4`) and `StateService` (`i32::MIN`).
    ///
    /// Routes directly to [`StoreSnapshot::scan_plain_contract_state`] so
    /// multi-table `MDBX` stores scan only the hot `state` table without reading
    /// or decompressing tens of millions of cold ledger blocks/transactions.
    pub fn scan_plain_contract_state(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.refresh_if_store_changed();
        const LEDGER_ID: i32 = -4;
        const STATE_SERVICE_ID: i32 = i32::MIN;

        // Read child overlay before querying backing/parent so a concurrent
        // `merge_from_child` cannot hide writes between the two reads.
        let mut overlays: Vec<(Vec<u8>, Option<Vec<u8>>)> = {
            let state = self.shared.inner.read();
            state
                .dictionary
                .iter()
                .filter(|(k, _)| k.id != LEDGER_ID && k.id != STATE_SERVICE_ID)
                .map(|(k, trackable)| {
                    let val = match trackable.state {
                        TrackState::Added | TrackState::Changed | TrackState::None => {
                            Some(trackable.item.value_bytes().into_owned())
                        }
                        TrackState::Deleted | TrackState::NotFound => None,
                    };
                    (k.to_array(), val)
                })
                .collect()
        };

        let mut base: Vec<(Vec<u8>, Vec<u8>)> = match &self.backing {
            Some(super::StoreBacking::Snapshot(snapshot)) => snapshot.scan_plain_contract_state(),
            Some(super::StoreBacking::Store(store)) => store.snapshot().scan_plain_contract_state(),
            Some(super::StoreBacking::Callbacks(_)) => self
                .backing_find(None, SeekDirection::Forward)
                .unwrap_or_default()
                .into_iter()
                .filter(|(k, _)| k.id != LEDGER_ID && k.id != STATE_SERVICE_ID)
                .map(|(k, v)| (k.to_array(), v.into_bytes()))
                .collect(),
            None => match &self.commit_parent {
                Some(parent) => parent.scan_plain_contract_state(),
                None => Vec::new(),
            },
        };

        if overlays.is_empty() {
            base.sort_by(|a, b| a.0.cmp(&b.0));
            return base;
        }

        base.sort_by(|a, b| a.0.cmp(&b.0));
        overlays.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let mut merged = Vec::with_capacity(base.len() + overlays.len());
        let mut bi = base.into_iter().peekable();
        let mut oi = overlays.into_iter().peekable();
        loop {
            match (bi.peek(), oi.peek()) {
                (Some((bk, _)), Some((ok, _))) => match bk.cmp(ok) {
                    std::cmp::Ordering::Less => merged.push(bi.next().unwrap()),
                    std::cmp::Ordering::Greater => {
                        if let (k, Some(v)) = oi.next().unwrap() {
                            merged.push((k, v));
                        }
                    }
                    std::cmp::Ordering::Equal => {
                        let _ = bi.next();
                        if let (k, Some(v)) = oi.next().unwrap() {
                            merged.push((k, v));
                        }
                    }
                },
                (Some(_), None) => {
                    merged.extend(bi);
                    break;
                }
                (None, Some(_)) => {
                    for (k, v) in oi {
                        if let Some(v) = v {
                            merged.push((k, v));
                        }
                    }
                    break;
                }
                (None, None) => break,
            }
        }
        merged
    }
}
