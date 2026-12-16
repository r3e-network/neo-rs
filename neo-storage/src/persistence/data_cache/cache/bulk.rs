//! Raw-byte multi-get and side-channel bulk write helpers for `PersistenceDataCache`.

use super::*;

pub(crate) type StoreMultiGetRawFn = dyn Fn(&[&[u8]]) -> Vec<Option<Vec<u8>>> + Send + Sync;

impl PersistenceDataCache {
    /// Installs a raw-byte batched lookup delegate bypassing `StorageKey`/`StorageItem` wrapping.
    pub fn set_store_multi_get_raw<F>(&mut self, multi_get_raw: F)
    where
        F: Fn(&[&[u8]]) -> Vec<Option<Vec<u8>>> + Send + Sync + 'static,
    {
        self.store_multi_get_raw = Some(Arc::new(multi_get_raw));
    }

    /// Returns `true` when no other clone shares this cache's backing `InnerState`.
    #[inline]
    pub(crate) fn is_exclusively_owned(&self) -> bool {
        Arc::strong_count(&self.state) == 1
    }

    /// Returns the number of pending changes.
    pub fn pending_change_count(&self) -> usize {
        let state = self.state.read();
        let dict_count = state
            .dictionary
            .values()
            .filter(|t| {
                matches!(
                    t.state,
                    TrackState::Added | TrackState::Changed | TrackState::Deleted
                )
            })
            .count();
        dict_count + state.bulk_raw_writes.len()
    }

    /// Returns true if there are any pending changes.
    pub fn has_pending_changes(&self) -> bool {
        let state = self.state.read();
        !state.bulk_raw_writes.is_empty()
            || state.dictionary.values().any(|t| {
                matches!(
                    t.state,
                    TrackState::Added | TrackState::Changed | TrackState::Deleted
                )
            })
    }

    /// Returns whether raw `STATE_ROOT_STORAGE_ID` writes can bypass `dictionary` on this cache.
    #[inline]
    pub(super) fn can_stage_bulk_raw_writes(&self) -> bool {
        !self.read_only
            && !self.has_on_update.load(Ordering::Acquire)
            && !self.has_access_observer.load(Ordering::Relaxed)
            && (self.store_multi_get_raw.is_some()
                || self
                    .commit_parent
                    .as_ref()
                    .is_some_and(|parent| parent.can_stage_bulk_raw_writes()))
    }

    #[inline]
    pub(super) fn raw_key_prefix_bit(raw_key: &[u8]) -> u64 {
        match raw_key.get(4).copied() {
            Some(prefix) => 1u64 << (prefix & 63),
            None => 1u64 << 63,
        }
    }

    #[inline]
    pub(super) fn storage_key_raw_prefix_bit(key: &StorageKey) -> u64 {
        match key.key().first().copied() {
            Some(prefix) => 1u64 << (prefix & 63),
            None => 1u64 << 63,
        }
    }

    /// Reads an uncommitted raw `STATE_ROOT_STORAGE_ID` (`i32::MIN`) write staged in `bulk_raw_writes`.
    #[inline]
    pub(super) fn try_get_bulk_raw_state_root_entry(
        &self,
        key: &StorageKey,
    ) -> Option<StorageItem> {
        if key.id != i32::MIN {
            return None;
        }
        let mask = self.bulk_raw_prefix_mask.load(Ordering::Acquire);
        if mask == 0 || (mask & Self::storage_key_raw_prefix_bit(key)) == 0 {
            return None;
        }
        let raw_key = key.to_array();
        let state = self.state.read();
        state
            .bulk_raw_writes
            .iter()
            .rev()
            .find(|(candidate, _)| candidate.as_slice() == raw_key.as_slice())
            .map(|(_, value)| StorageItem::from_bytes(value.clone()))
    }

    /// Reads a batch of raw `STATE_ROOT_STORAGE_ID` (`i32::MIN`) keys directly through
    /// the backing store snapshot when no dictionary entries or observers intercept them.
    ///
    /// Returns `None` when the cache has no raw delegate, has an access observer,
    /// or has pending dictionary writes under `i32::MIN`.
    pub fn try_multi_get_raw_uncached_for_state_root(
        &self,
        raw_keys: &[&[u8]],
    ) -> Option<Vec<Option<Vec<u8>>>> {
        if self.has_access_observer.load(Ordering::Relaxed) {
            return None;
        }
        if raw_keys.is_empty() {
            return Some(Vec::new());
        }
        self.refresh_if_store_changed();

        let mut requested_mask = 0u64;
        for &raw_key in raw_keys {
            requested_mask |= Self::raw_key_prefix_bit(raw_key);
        }

        let state = self.state.read();
        if (state.state_root_dict_prefix_mask & requested_mask) != 0 {
            return None;
        }
        let bulk_has_requested =
            (self.bulk_raw_prefix_mask.load(Ordering::Acquire) & requested_mask) != 0;
        if !bulk_has_requested || state.bulk_raw_writes.is_empty() {
            if let Some(store_multi_get_raw) = self.store_multi_get_raw.as_ref() {
                let getter = Arc::clone(store_multi_get_raw);
                drop(state);
                return Some(getter(raw_keys));
            }
            if let Some(parent) = self.commit_parent.as_ref() {
                let parent = Arc::clone(parent);
                drop(state);
                return parent.try_multi_get_raw_uncached_for_state_root(raw_keys);
            }
            return None;
        }
        let store_multi_get_raw = self.store_multi_get_raw.as_ref();

        // Rare case where a caller already staged raw writes on this uncommitted snapshot.
        let mut results = vec![None; raw_keys.len()];
        let mut miss_indices = Vec::new();
        let mut miss_keys = Vec::new();
        for (idx, &raw_key) in raw_keys.iter().enumerate() {
            if let Some((_, val)) = state
                .bulk_raw_writes
                .iter()
                .rev()
                .find(|(k, _)| k.as_slice() == raw_key)
            {
                results[idx] = Some(val.clone());
            } else {
                miss_indices.push(idx);
                miss_keys.push(raw_key);
            }
        }
        drop(state);
        if !miss_keys.is_empty() {
            let fetched = if let Some(getter) = store_multi_get_raw {
                getter(&miss_keys)
            } else {
                self.commit_parent
                    .as_ref()?
                    .try_multi_get_raw_uncached_for_state_root(&miss_keys)?
            };
            for (idx, val) in miss_indices.into_iter().zip(fetched) {
                results[idx] = val;
            }
        }
        Some(results)
    }

    /// Stages pre-serialized content-addressed raw `(key, value)` puts from an
    /// exact-size iterator directly into the raw side channel, avoiding an
    /// intermediate batch `Vec` on the common staged-write path.
    ///
    /// Falls back cleanly to [`Self::try_update_batch_uncached`] on observed caches
    /// or caches without a raw multi-get backing view.
    pub fn stage_bulk_raw_writes_iter<I>(&self, entries: I) -> DataCacheResult
    where
        I: ExactSizeIterator<Item = (Vec<u8>, Vec<u8>)>,
    {
        self.ensure_writable()?;
        if entries.len() == 0 {
            return Ok(());
        }
        if !self.can_stage_bulk_raw_writes() {
            let wrapped: Vec<(StorageKey, StorageItem)> = entries
                .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                .collect();
            return self.try_update_batch_uncached(wrapped);
        }

        let mut mask = 0u64;
        let mut state = self.state.write();
        state.bulk_raw_writes.reserve(entries.len());
        for (key, value) in entries {
            mask |= Self::raw_key_prefix_bit(&key);
            state.bulk_raw_writes.push((key, value));
        }
        self.bulk_raw_prefix_mask.fetch_or(mask, Ordering::Release);
        Ok(())
    }

    /// Stages pre-serialized content-addressed raw `(key, value)` puts without
    /// inserting into `dictionary`, `read_cache`, or `hot_key_cache`.
    ///
    /// Falls back cleanly to [`Self::try_update_batch_uncached`] on observed caches
    /// or caches without a raw multi-get backing view.
    pub fn stage_bulk_raw_writes(&self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> DataCacheResult {
        self.ensure_writable()?;
        if entries.is_empty() {
            return Ok(());
        }
        if !self.can_stage_bulk_raw_writes() {
            let wrapped: Vec<(StorageKey, StorageItem)> = entries
                .into_iter()
                .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                .collect();
            return self.try_update_batch_uncached(wrapped);
        }

        let mut mask = 0u64;
        for (k, _) in &entries {
            mask |= Self::raw_key_prefix_bit(k);
        }
        let mut state = self.state.write();
        if state.bulk_raw_writes.is_empty()
            && entries.capacity() >= state.bulk_raw_writes.capacity()
        {
            state.bulk_raw_writes = entries;
        } else {
            state.bulk_raw_writes.extend(entries);
        }
        self.bulk_raw_prefix_mask.fetch_or(mask, Ordering::Release);
        Ok(())
    }

    /// Stages one pre-serialized raw `(key, value)` put without allocating a
    /// temporary outer batch vector.
    pub fn stage_bulk_raw_write(&self, key: Vec<u8>, value: Vec<u8>) -> DataCacheResult {
        self.ensure_writable()?;
        if !self.can_stage_bulk_raw_writes() {
            let wrapped = vec![(StorageKey::from_bytes(&key), StorageItem::from_bytes(value))];
            return self.try_update_batch_uncached(wrapped);
        }

        let mask = Self::raw_key_prefix_bit(&key);
        let mut state = self.state.write();
        state.bulk_raw_writes.push((key, value));
        self.bulk_raw_prefix_mask.fetch_or(mask, Ordering::Release);
        Ok(())
    }

    /// Stages one pre-serialized singleton raw `(key, value)` put that supersedes any prior
    /// uncommitted write to the exact same `key`, preventing O(batch) duplicate accumulation.
    pub fn stage_bulk_raw_singleton_write(&self, key: Vec<u8>, value: Vec<u8>) -> DataCacheResult {
        self.ensure_writable()?;
        if !self.can_stage_bulk_raw_writes() {
            let wrapped = vec![(StorageKey::from_bytes(&key), StorageItem::from_bytes(value))];
            return self.try_update_batch_uncached(wrapped);
        }

        let mask = Self::raw_key_prefix_bit(&key);
        let mut state = self.state.write();
        if (self.singleton_raw_prefix_mask.load(Ordering::Acquire) & mask) != 0
            && (self.bulk_raw_prefix_mask.load(Ordering::Acquire) & mask) != 0
            && let Some((_, existing_val)) = state
                .bulk_raw_writes
                .iter_mut()
                .rev()
                .find(|(candidate, _)| candidate.as_slice() == key.as_slice())
        {
            *existing_val = value;
            return Ok(());
        }
        state.bulk_raw_writes.push((key, value));
        self.bulk_raw_prefix_mask.fetch_or(mask, Ordering::Release);
        self.singleton_raw_prefix_mask
            .fetch_or(mask, Ordering::Release);
        Ok(())
    }

    pub(crate) fn merge_bulk_raw_entries<I>(&self, entries: I, raw_mask: u64, singleton_mask: u64)
    where
        I: IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
    {
        let mut state = self.state.write();
        if singleton_mask == 0
            || (self.singleton_raw_prefix_mask.load(Ordering::Acquire) & singleton_mask) == 0
        {
            state.bulk_raw_writes.extend(entries);
        } else {
            let parent_raw_mask = self.bulk_raw_prefix_mask.load(Ordering::Acquire);
            for (k, v) in entries {
                let bit = Self::raw_key_prefix_bit(&k);
                if (singleton_mask & bit) != 0
                    && (parent_raw_mask & bit) != 0
                    && let Some((_, existing_val)) = state
                        .bulk_raw_writes
                        .iter_mut()
                        .rev()
                        .find(|(candidate, _)| candidate.as_slice() == k.as_slice())
                {
                    *existing_val = v;
                } else {
                    state.bulk_raw_writes.push((k, v));
                }
            }
        }
        self.bulk_raw_prefix_mask
            .fetch_or(raw_mask, Ordering::Release);
        if singleton_mask != 0 {
            self.singleton_raw_prefix_mask
                .fetch_or(singleton_mask, Ordering::Release);
        }
    }

    /// Iterator variant of [`Self::stage_commit_only_raw_writes`] avoiding an
    /// intermediate batch `Vec` when the caller already holds an exact-size
    /// iterator of raw entries.
    pub fn stage_commit_only_raw_writes_iter<I>(&self, entries: I) -> DataCacheResult
    where
        I: ExactSizeIterator<Item = (Vec<u8>, Vec<u8>)>,
    {
        self.ensure_writable()?;
        if entries.len() == 0 {
            return Ok(());
        }
        if !self.can_stage_bulk_raw_writes() {
            let wrapped: Vec<(StorageKey, StorageItem)> = entries
                .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                .collect();
            return self.try_update_batch_uncached(wrapped);
        }

        let mut state = self.state.write();
        state.bulk_raw_writes.reserve(entries.len());
        state.bulk_raw_writes.extend(entries);
        // Mark bulk_raw_prefix_mask non-zero so merge_from_child/commit_and_drain see staged commit-only puts.
        self.bulk_raw_prefix_mask
            .fetch_or(1u64 << 63, Ordering::Release);
        Ok(())
    }

    /// Stages pre-serialized raw `(key, value)` writes strictly for commit time
    /// (bypassing `dictionary`, sorting, and `bulk_raw_prefix_mask`), falling back to
    /// `try_update_batch_uncached` when raw bulk writes cannot bypass overlays/observers.
    ///
    /// Callers must invoke this only when no subsequent reads in the same uncommitted
    /// transaction target these keys.
    pub fn stage_commit_only_raw_writes(
        &self,
        entries: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> DataCacheResult {
        self.ensure_writable()?;
        if entries.is_empty() {
            return Ok(());
        }
        if !self.can_stage_bulk_raw_writes() {
            let wrapped: Vec<(StorageKey, StorageItem)> = entries
                .into_iter()
                .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                .collect();
            return self.try_update_batch_uncached(wrapped);
        }

        let mut state = self.state.write();
        if state.bulk_raw_writes.is_empty()
            && entries.capacity() >= state.bulk_raw_writes.capacity()
        {
            state.bulk_raw_writes = entries;
        } else {
            state.bulk_raw_writes.extend(entries);
        }
        // Mark bulk_raw_prefix_mask non-zero so merge_from_child/commit_and_drain see staged commit-only puts.
        self.bulk_raw_prefix_mask
            .fetch_or(1u64 << 63, Ordering::Release);
        Ok(())
    }

    /// Passes borrowed modified dictionary entries AND raw side-channel puts to `f`.
    pub(crate) fn with_tracked_and_raw_entries<R>(
        &self,
        f: impl FnOnce(&mut [(&StorageKey, Option<&[u8]>)], &[(Vec<u8>, Vec<u8>)]) -> R,
    ) -> R {
        let state = self.state.read();
        let mut entries: Vec<(&StorageKey, Option<&[u8]>)> =
            Vec::with_capacity(state.dictionary.len());
        let mut needs_cow = false;
        for (key, trackable) in &state.dictionary {
            match trackable.state {
                TrackState::Added | TrackState::Changed => {
                    if let Some(slice) = trackable.item.borrowed_value() {
                        entries.push((key, Some(slice)));
                    } else {
                        needs_cow = true;
                        break;
                    }
                }
                TrackState::Deleted => entries.push((key, None)),
                TrackState::None | TrackState::NotFound => {}
            }
        }
        if !needs_cow {
            return f(&mut entries, &state.bulk_raw_writes);
        }

        let owned: Vec<(&StorageKey, Option<_>)> = state
            .dictionary
            .iter()
            .filter_map(|(key, trackable)| match trackable.state {
                TrackState::Added | TrackState::Changed => {
                    Some((key, Some(trackable.item.value_bytes())))
                }
                TrackState::Deleted => Some((key, None)),
                TrackState::None | TrackState::NotFound => None,
            })
            .collect();
        let mut fallback_entries: Vec<(&StorageKey, Option<&[u8]>)> = owned
            .iter()
            .map(|(key, value)| (*key, value.as_deref()))
            .collect();
        f(&mut fallback_entries, &state.bulk_raw_writes)
    }

    /// Owned-raw variant of [`Self::with_tracked_and_raw_entries`] that moves the
    /// staged `bulk_raw_writes` into `f` instead of borrowing them.
    pub(crate) fn with_tracked_and_owned_raw_entries<R>(
        &self,
        f: impl FnOnce(&mut [(&StorageKey, Option<&[u8]>)], Vec<(Vec<u8>, Vec<u8>)>) -> R,
    ) -> R {
        let mut state = self.state.write();
        let raw_puts = std::mem::take(&mut state.bulk_raw_writes);
        if !raw_puts.is_empty() {
            self.bulk_raw_prefix_mask.store(0, Ordering::Release);
            self.singleton_raw_prefix_mask.store(0, Ordering::Release);
        }
        let mut entries: Vec<(&StorageKey, Option<&[u8]>)> =
            Vec::with_capacity(state.dictionary.len());
        let mut needs_cow = false;
        for (key, trackable) in &state.dictionary {
            match trackable.state {
                TrackState::Added | TrackState::Changed => {
                    if let Some(slice) = trackable.item.borrowed_value() {
                        entries.push((key, Some(slice)));
                    } else {
                        needs_cow = true;
                        break;
                    }
                }
                TrackState::Deleted => entries.push((key, None)),
                TrackState::None | TrackState::NotFound => {}
            }
        }
        if !needs_cow {
            return f(&mut entries, raw_puts);
        }

        let owned: Vec<(&StorageKey, Option<_>)> = state
            .dictionary
            .iter()
            .filter_map(|(key, trackable)| match trackable.state {
                TrackState::Added | TrackState::Changed => {
                    Some((key, Some(trackable.item.value_bytes())))
                }
                TrackState::Deleted => Some((key, None)),
                TrackState::None | TrackState::NotFound => None,
            })
            .collect();
        let mut fallback_entries: Vec<(&StorageKey, Option<&[u8]>)> = owned
            .iter()
            .map(|(key, value)| (*key, value.as_deref()))
            .collect();
        f(&mut fallback_entries, raw_puts)
    }

    /// Drains all modified dictionary entries and staged raw puts as owned raw
    /// byte pairs. Only safe when the cache is consumed by this commit (no future
    /// reads or writes) and the backend commit is infallible once it takes
    /// ownership of the drained state.
    pub(crate) fn drain_owned_entry_changes(
        &self,
    ) -> (Vec<(Vec<u8>, Option<Vec<u8>>)>, Vec<(Vec<u8>, Vec<u8>)>) {
        let mut state = self.state.write();
        let raw_puts = std::mem::take(&mut state.bulk_raw_writes);
        if !raw_puts.is_empty() {
            self.bulk_raw_prefix_mask.store(0, Ordering::Release);
            self.singleton_raw_prefix_mask.store(0, Ordering::Release);
        }
        let dict = std::mem::take(&mut state.dictionary);
        state.live_cells.clear();
        state.state_root_dict_prefix_mask = 0;
        self.dictionary_non_empty.store(false, Ordering::Release);
        self.pending_native_writes_mask.store(0, Ordering::Release);
        let mut entries = Vec::with_capacity(dict.len());
        for (key, trackable) in dict {
            match trackable.state {
                TrackState::Added | TrackState::Changed => {
                    entries.push((key.to_array(), Some(trackable.item.into_bytes())));
                }
                TrackState::Deleted => entries.push((key.to_array(), None)),
                TrackState::None | TrackState::NotFound => {}
            }
        }
        (entries, raw_puts)
    }

    /// Pre-warms missing keys from backing storage in a single batched `multi_get`
    /// and caches hits as `TrackState::None` so subsequent parallel overlay reads
    /// avoid serialized store lock contention.
    pub fn prewarm_keys(&self, keys: &[StorageKey]) {
        if keys.is_empty() || !self.config.track_reads_in_write_cache || self.read_only {
            return;
        }
        self.refresh_if_store_changed();

        let missing: Vec<StorageKey> = if self.dictionary_non_empty.load(Ordering::Acquire) {
            let state = self.state.read();
            keys.iter()
                .filter(|key| !state.dictionary.contains_key(*key))
                .cloned()
                .collect()
        } else {
            keys.to_vec()
        };
        if missing.is_empty() {
            return;
        }

        let fetched = self.try_multi_get_unobserved(&missing);
        let mut state = self.state.write();
        let mut inserted_any = false;
        for (key, item_opt) in missing.into_iter().zip(fetched) {
            if let Some(item) = item_opt
                && state.dictionary.len() < self.config.max_entries
                && !state.dictionary.contains_key(&key)
            {
                state
                    .dictionary
                    .insert(key, Trackable::new(item, TrackState::None));
                inserted_any = true;
            }
        }
        if inserted_any {
            self.dictionary_non_empty.store(true, Ordering::Release);
        }
    }
}
