//! Raw-byte multi-get and side-channel bulk write helpers for `PersistenceDataCache`.

use super::*;

pub(crate) type StoreMultiGetRawFn = dyn Fn(&[&[u8]]) -> Vec<Option<Vec<u8>>> + Send + Sync;

impl PersistenceDataCache {
    /// Installs a raw-byte batched lookup delegate bypassing `StorageKey`/`StorageItem` wrapping.
    pub fn set_store_multi_get_raw<F>(&mut self, multi_get_raw: F)
    where
        F: Fn(&[&[u8]]) -> Vec<Option<Vec<u8>>> + Send + Sync + 'static,
    {
        self.callbacks_mut().store_multi_get_raw = Some(Arc::new(multi_get_raw));
    }

    /// Returns `true` when no other clone shares this cache's backing `SharedCacheState`.
    #[inline]
    pub(crate) fn is_exclusively_owned(&self) -> bool {
        Arc::strong_count(&self.shared) == 1
    }

    /// Returns the number of pending changes.
    pub fn pending_change_count(&self) -> usize {
        let state = self.shared.inner.read();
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
        dict_count
            + state.bulk_raw_writes.len()
            + state.owned_raw_writes.len()
            + state.singleton_raw_writes.len()
    }

    /// Returns true if there are any pending changes.
    pub fn has_pending_changes(&self) -> bool {
        // Load raw masks before dictionary_non_empty (reversing commit_writable's Release order).
        if self
            .shared
            .singleton_raw_prefix_mask
            .load(Ordering::Acquire)
            == 0
            && self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) == 0
            && !self.shared.dictionary_non_empty.load(Ordering::Acquire)
        {
            return false;
        }
        let state = self.shared.inner.read();
        !state.bulk_raw_writes.is_empty()
            || !state.owned_raw_writes.is_empty()
            || !state.singleton_raw_writes.is_empty()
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
            && (self.has_backing_multi_get_raw()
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

    /// Reads an uncommitted raw `STATE_ROOT_STORAGE_ID` (`i32::MIN`) write staged in
    /// `singleton_raw_writes` or `bulk_raw_writes`, passing its borrowed value bytes to `f`.
    #[inline]
    pub(super) fn try_with_bulk_raw_state_root_entry<R>(
        &self,
        key: &StorageKey,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        if key.id != i32::MIN {
            return None;
        }
        let prefix_bit = Self::storage_key_raw_prefix_bit(key);
        let singleton_maybe = (self
            .shared
            .singleton_raw_prefix_mask
            .load(Ordering::Acquire)
            & prefix_bit)
            != 0;
        let bulk_maybe =
            (self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) & prefix_bit) != 0;
        if !singleton_maybe && !bulk_maybe {
            return None;
        }
        key.with_serialized_bytes(|raw_key| {
            let state = self.shared.inner.read();
            if !state.singleton_raw_writes.is_empty()
                && let Some((_, value)) = state
                    .singleton_raw_writes
                    .iter()
                    .rev()
                    .find(|(candidate, _)| candidate.as_slice() == raw_key)
            {
                return Some(f(value.as_slice()));
            }
            let bulk_maybe =
                (self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) & prefix_bit) != 0;
            if bulk_maybe {
                return state.lookup_bulk_or_owned_raw(raw_key).map(f);
            }
            None
        })
    }

    /// Reads an uncommitted raw `STATE_ROOT_STORAGE_ID` (`i32::MIN`) write staged in
    /// `singleton_raw_writes` or `bulk_raw_writes`.
    #[inline]
    pub(super) fn try_get_bulk_raw_state_root_entry(
        &self,
        key: &StorageKey,
    ) -> Option<StorageItem> {
        self.try_with_bulk_raw_state_root_entry(key, |bytes| {
            StorageItem::from_bytes(bytes.to_vec())
        })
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

        let state = self.shared.inner.read();
        if (state.state_root_dict_prefix_mask & requested_mask) != 0 {
            return None;
        }
        let bulk_has_requested =
            (self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) & requested_mask) != 0;
        let singleton_has_requested = (self
            .shared
            .singleton_raw_prefix_mask
            .load(Ordering::Acquire)
            & requested_mask)
            != 0;
        if (!bulk_has_requested
            || (state.bulk_raw_writes.is_empty() && state.owned_raw_writes.is_empty()))
            && (!singleton_has_requested || state.singleton_raw_writes.is_empty())
        {
            if self.has_backing_multi_get_raw() {
                drop(state);
                return self.backing_multi_get_raw(raw_keys);
            }
            if let Some(parent) = self.commit_parent.as_ref() {
                let parent = Arc::clone(parent);
                drop(state);
                return parent.try_multi_get_raw_uncached_for_state_root(raw_keys);
            }
            return None;
        }

        // Lookup staged raw writes via lazy O(1) RawWriteIndex under a single lock.
        let mut results = vec![None; raw_keys.len()];
        let mut miss_indices = Vec::new();
        let mut miss_keys = Vec::new();
        if bulk_has_requested {
            let lookup_bulk = state.bulk_or_owned_raw_lookup();
            for (idx, &raw_key) in raw_keys.iter().enumerate() {
                let found = if singleton_has_requested {
                    state
                        .singleton_raw_writes
                        .iter()
                        .rev()
                        .find(|(k, _)| k.as_slice() == raw_key)
                        .map(|(_, v)| v.as_slice())
                } else {
                    None
                }
                .or_else(|| lookup_bulk.get(raw_key));
                if let Some(val) = found {
                    results[idx] = Some(val.to_vec());
                } else {
                    miss_indices.push(idx);
                    miss_keys.push(raw_key);
                }
            }
        } else {
            for (idx, &raw_key) in raw_keys.iter().enumerate() {
                let found = state
                    .singleton_raw_writes
                    .iter()
                    .rev()
                    .find(|(k, _)| k.as_slice() == raw_key)
                    .map(|(_, v)| v.as_slice());
                if let Some(val) = found {
                    results[idx] = Some(val.to_vec());
                } else {
                    miss_indices.push(idx);
                    miss_keys.push(raw_key);
                }
            }
        }
        drop(state);
        if !miss_keys.is_empty() {
            let fetched = if let Some(values) = self.backing_multi_get_raw(&miss_keys) {
                values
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

    pub(super) fn demote_higher_tiers_to_bulk(&self, state: &mut InnerState) {
        if state.owned_raw_writes.is_empty() && state.singleton_raw_writes.is_empty() {
            return;
        }
        if !state.owned_raw_writes.is_empty() {
            for (k, v) in state.owned_raw_writes.drain(..) {
                state.bulk_raw_writes.push(&k, &v);
            }
        }
        if !state.singleton_raw_writes.is_empty() {
            let mut mask = 0u64;
            for (k, v) in state.singleton_raw_writes.drain(..) {
                mask |= Self::raw_key_prefix_bit(&k);
                state.bulk_raw_writes.push(&k, &v);
            }
            self.shared
                .bulk_raw_prefix_mask
                .fetch_or(mask, Ordering::Release);
        }
        state.raw_write_index.get_mut().clear();
    }

    pub(super) fn demote_singletons_to_owned(&self, state: &mut InnerState) {
        if state.singleton_raw_writes.is_empty() {
            return;
        }
        let mut mask = 0u64;
        state
            .owned_raw_writes
            .reserve(state.singleton_raw_writes.len());
        for (k, v) in state.singleton_raw_writes.drain(..) {
            mask |= Self::raw_key_prefix_bit(&k);
            state.owned_raw_writes.push((k, v));
        }
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(mask, Ordering::Release);
        state.raw_write_index.get_mut().clear();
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
        let mut state = self.shared.inner.write();
        self.demote_singletons_to_owned(&mut state);
        state.owned_raw_writes.reserve(entries.len());
        for (key, value) in entries {
            mask |= Self::raw_key_prefix_bit(&key);
            state.owned_raw_writes.push((key, value));
        }
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(mask, Ordering::Release);
        Ok(())
    }

    /// Stages borrowed `(key, value)` slices directly into the flat raw write arena
    /// without allocating per-entry `Vec<u8>` buffers.
    pub fn stage_bulk_raw_slice(&self, key: &[u8], value: &[u8]) -> DataCacheResult {
        self.ensure_writable()?;
        if !self.can_stage_bulk_raw_writes() {
            let wrapped = vec![(
                StorageKey::from_bytes(key),
                StorageItem::from_bytes(value.to_vec()),
            )];
            return self.try_update_batch_uncached(wrapped);
        }

        let mask = Self::raw_key_prefix_bit(key);
        let mut state = self.shared.inner.write();
        self.demote_higher_tiers_to_bulk(&mut state);
        state.bulk_raw_writes.push(key, value);
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(mask, Ordering::Release);
        Ok(())
    }

    /// Stages content-addressed `(key_suffix, value)` node slices sharing `key_prefix`
    /// using a stack-allocated key buffer directly into the flat raw write arena
    /// (zero heap allocations per node when `key_prefix.len() + key_suffix.len() <= 64`).
    pub fn stage_bulk_raw_prefixed_nodes<'a, I>(
        &self,
        key_prefix: &[u8],
        total_value_bytes: usize,
        nodes: I,
    ) -> DataCacheResult
    where
        I: ExactSizeIterator<Item = (&'a [u8], &'a [u8])>,
    {
        self.ensure_writable()?;
        let count = nodes.len();
        if count == 0 {
            return Ok(());
        }
        if !self.can_stage_bulk_raw_writes() {
            let mut key_buf = Vec::with_capacity(key_prefix.len() + 32);
            let mut wrapped = Vec::with_capacity(count);
            for (suffix, value) in nodes {
                key_buf.clear();
                key_buf.extend_from_slice(key_prefix);
                key_buf.extend_from_slice(suffix);
                wrapped.push((
                    StorageKey::from_bytes(&key_buf),
                    StorageItem::from_bytes(value.to_vec()),
                ));
            }
            return self.try_update_batch_uncached(wrapped);
        }

        let mut mask = if key_prefix.len() >= 5 {
            Self::raw_key_prefix_bit(key_prefix)
        } else {
            0u64
        };
        let mut stack_key = [0u8; 64];
        let prefix_len = key_prefix.len();
        if prefix_len <= stack_key.len() {
            stack_key[..prefix_len].copy_from_slice(key_prefix);
        }
        let mut heap_key = Vec::new();
        let mut state = self.shared.inner.write();
        self.demote_higher_tiers_to_bulk(&mut state);
        state.bulk_raw_writes.reserve(
            count,
            count
                .saturating_mul(prefix_len.saturating_add(32))
                .saturating_add(total_value_bytes),
        );
        for (suffix, value) in nodes {
            let total_key_len = prefix_len.saturating_add(suffix.len());
            if total_key_len <= stack_key.len() {
                stack_key[prefix_len..total_key_len].copy_from_slice(suffix);
                let full_key = &stack_key[..total_key_len];
                mask |= Self::raw_key_prefix_bit(full_key);
                state.bulk_raw_writes.push(full_key, value);
            } else {
                heap_key.clear();
                heap_key.extend_from_slice(key_prefix);
                heap_key.extend_from_slice(suffix);
                mask |= Self::raw_key_prefix_bit(&heap_key);
                state.bulk_raw_writes.push(&heap_key, value);
            }
        }
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(mask, Ordering::Release);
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
        for (key, _) in &entries {
            mask |= Self::raw_key_prefix_bit(key);
        }
        let mut state = self.shared.inner.write();
        self.demote_singletons_to_owned(&mut state);
        if state.owned_raw_writes.is_empty() {
            state.owned_raw_writes = entries;
        } else {
            state.owned_raw_writes.extend(entries);
        }
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(mask, Ordering::Release);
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
        let mut state = self.shared.inner.write();
        self.demote_singletons_to_owned(&mut state);
        state.owned_raw_writes.push((key, value));
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(mask, Ordering::Release);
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
        let mut state = self.shared.inner.write();
        if let Some((_, existing_val)) = state
            .singleton_raw_writes
            .iter_mut()
            .find(|(candidate, _)| candidate.as_slice() == key.as_slice())
        {
            *existing_val = value;
            return Ok(());
        }
        state.singleton_raw_writes.push((key, value));
        self.shared
            .singleton_raw_prefix_mask
            .fetch_or(mask, Ordering::Release);
        Ok(())
    }

    pub(crate) fn merge_bulk_raw_arena(&self, arena: RawWriteArena, raw_mask: u64) {
        let mut state = self.shared.inner.write();
        if !arena.is_empty() {
            self.demote_higher_tiers_to_bulk(&mut state);
        }
        if state.bulk_raw_writes.is_empty() {
            state.bulk_raw_writes = arena;
        } else {
            state.bulk_raw_writes.append_arena(&arena);
        }
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(raw_mask, Ordering::Release);
    }

    pub(crate) fn merge_owned_raw_entries(&self, entries: Vec<(Vec<u8>, Vec<u8>)>, raw_mask: u64) {
        let mut state = self.shared.inner.write();
        if !entries.is_empty() {
            self.demote_singletons_to_owned(&mut state);
        }
        if state.owned_raw_writes.is_empty() {
            state.owned_raw_writes = entries;
        } else {
            state.owned_raw_writes.extend(entries);
        }
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(raw_mask, Ordering::Release);
    }

    pub(crate) fn merge_singleton_raw_entries<I>(&self, entries: I, singleton_mask: u64)
    where
        I: IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
    {
        let mut state = self.shared.inner.write();
        for (k, v) in entries {
            if let Some((_, existing_val)) = state
                .singleton_raw_writes
                .iter_mut()
                .find(|(candidate, _)| candidate.as_slice() == k.as_slice())
            {
                *existing_val = v;
            } else {
                state.singleton_raw_writes.push((k, v));
            }
        }
        if singleton_mask != 0 {
            self.shared
                .singleton_raw_prefix_mask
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

        let mut state = self.shared.inner.write();
        self.demote_singletons_to_owned(&mut state);
        state.owned_raw_writes.extend(entries);
        // Mark bulk_raw_prefix_mask non-zero so merge_from_child/commit_and_drain see staged commit-only puts.
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(1u64 << 63, Ordering::Release);
        Ok(())
    }

    /// Stages a pre-packed [`RawWriteArena`] strictly for commit time without
    /// allocating per-entry `Vec<u8>` buffers or entering `dictionary`.
    ///
    /// Falls back cleanly to [`Self::try_update_batch_uncached`] on observed caches
    /// or caches without a raw multi-get backing view.
    pub fn stage_commit_only_raw_arena(&self, arena: RawWriteArena) -> DataCacheResult {
        self.ensure_writable()?;
        if arena.is_empty() {
            return Ok(());
        }
        if !self.can_stage_bulk_raw_writes() {
            let mut wrapped = Vec::with_capacity(arena.len());
            for (k, v) in arena.iter() {
                wrapped.push((
                    StorageKey::from_bytes(k),
                    StorageItem::from_bytes(v.to_vec()),
                ));
            }
            return self.try_update_batch_uncached(wrapped);
        }

        let mut state = self.shared.inner.write();
        self.demote_higher_tiers_to_bulk(&mut state);
        if state.bulk_raw_writes.is_empty() {
            state.bulk_raw_writes = arena;
        } else {
            state.bulk_raw_writes.append_arena(&arena);
        }
        self.shared
            .bulk_raw_prefix_mask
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

        let mut state = self.shared.inner.write();
        self.demote_singletons_to_owned(&mut state);
        if state.owned_raw_writes.is_empty() {
            state.owned_raw_writes = entries;
        } else {
            state.owned_raw_writes.extend(entries);
        }
        self.shared
            .bulk_raw_prefix_mask
            .fetch_or(1u64 << 63, Ordering::Release);
        Ok(())
    }

    /// Passes borrowed modified dictionary entries together with borrowed flat raw
    /// write arena, owned raw puts, and singleton puts directly to `f` (zero cloning).
    #[allow(clippy::type_complexity)]
    pub(crate) fn with_tracked_and_raw_arena<R>(
        &self,
        f: impl FnOnce(
            &mut [(&StorageKey, Option<&[u8]>)],
            &RawWriteArena,
            &[(Vec<u8>, Vec<u8>)],
            &[(Vec<u8>, Vec<u8>)],
        ) -> R,
    ) -> R {
        let state = self.shared.inner.read();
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
            return f(
                &mut entries,
                &state.bulk_raw_writes,
                &state.owned_raw_writes,
                &state.singleton_raw_writes,
            );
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
        f(
            &mut fallback_entries,
            &state.bulk_raw_writes,
            &state.owned_raw_writes,
            &state.singleton_raw_writes,
        )
    }

    /// Takes staged raw writes in canonical last-write-wins precedence order:
    /// `bulk_raw_writes` -> `owned_raw_writes` -> `singleton_raw_writes`.
    fn take_ordered_raw_puts(&self, state: &mut InnerState) -> Vec<(Vec<u8>, Vec<u8>)> {
        let raw_arena = std::mem::take(&mut state.bulk_raw_writes);
        let owned_puts = std::mem::take(&mut state.owned_raw_writes);
        let singleton_puts = std::mem::take(&mut state.singleton_raw_writes);
        state.raw_write_index.get_mut().clear();
        if !raw_arena.is_empty() || !owned_puts.is_empty() {
            self.shared.bulk_raw_prefix_mask.store(0, Ordering::Release);
        }
        if !singleton_puts.is_empty() {
            self.shared
                .singleton_raw_prefix_mask
                .store(0, Ordering::Release);
        }
        let mut raw_puts = if raw_arena.is_empty() {
            owned_puts
        } else {
            let mut combined = Vec::with_capacity(
                raw_arena
                    .len()
                    .saturating_add(owned_puts.len())
                    .saturating_add(singleton_puts.len()),
            );
            for (k, v) in raw_arena.iter() {
                combined.push((k.to_vec(), v.to_vec()));
            }
            combined.extend(owned_puts);
            combined
        };
        if !singleton_puts.is_empty() {
            if raw_puts.is_empty() {
                raw_puts = singleton_puts;
            } else {
                raw_puts.extend(singleton_puts);
            }
        }
        raw_puts
    }

    /// Owned-raw variant that hands over staged raw puts for backends opting into
    /// `supports_owned_raw_commit()` without copying already-owned `(Vec<u8>, Vec<u8>)`
    /// batches.
    pub(crate) fn with_tracked_and_owned_raw_entries<R>(
        &self,
        f: impl FnOnce(&mut [(&StorageKey, Option<&[u8]>)], Vec<(Vec<u8>, Vec<u8>)>) -> R,
    ) -> R {
        let mut state = self.shared.inner.write();
        let raw_puts = self.take_ordered_raw_puts(&mut state);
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
        let mut state = self.shared.inner.write();
        let raw_puts = self.take_ordered_raw_puts(&mut state);
        let dict = std::mem::take(&mut state.dictionary);
        state.live_cells.clear();
        state.state_root_dict_prefix_mask = 0;
        self.shared.clear_dictionary_flags();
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
        let generation = self.refresh_if_store_changed();

        let missing: Vec<StorageKey> = if self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            let state = self.shared.inner.read();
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
        let mut state = self.shared.inner.write();
        if self.shared.observed_generation.load(Ordering::Relaxed) != generation {
            return;
        }
        let mut inserted_any = false;
        for (key, item_opt) in missing.into_iter().zip(fetched) {
            if state.dictionary.len() < self.config.max_entries
                && !state.dictionary.contains_key(&key)
            {
                match item_opt {
                    Some(item) => {
                        self.record_overlay_mirror(&mut state, &key, false);
                        state
                            .dictionary
                            .insert(key, Trackable::new(item, TrackState::None));
                    }
                    None => {
                        state.dictionary.insert(
                            key,
                            Trackable::new(StorageItem::default(), TrackState::NotFound),
                        );
                    }
                }
                inserted_any = true;
            }
        }
        if inserted_any {
            self.shared
                .dictionary_non_empty
                .store(true, Ordering::Release);
        }
    }
}
