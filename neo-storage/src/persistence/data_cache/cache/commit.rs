use super::*;
impl PersistenceDataCache {
    /// Attempt to add an item to the cache, returning an error when read-only.
    pub fn try_add(&self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        self.ensure_writable()?;
        self.refresh_if_store_changed();
        let observed = self.current_access_observer().map(|obs| (obs, key.clone()));
        self.add_writable(key, value)?;
        if let Some((observer, key)) = observed {
            observer.on_write(&key);
        }
        Ok(())
    }

    /// Attempt to update an item in the cache, returning an error when read-only.
    pub fn try_update(&self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        self.ensure_writable()?;
        self.refresh_if_store_changed();
        let observed = self.current_access_observer().map(|obs| (obs, key.clone()));
        self.update_writable(key, value)?;
        if let Some((observer, key)) = observed {
            observer.on_write(&key);
        }
        Ok(())
    }

    /// Attempt to delete an item in the cache, returning an error when read-only.
    pub fn try_delete(&self, key: &StorageKey) -> DataCacheResult {
        self.ensure_writable()?;
        self.refresh_if_store_changed();
        self.delete_writable(key);
        if let Some(observer) = self.current_access_observer() {
            observer.on_write(key);
        }
        Ok(())
    }

    pub(super) fn merge_entries_into_locked_state(
        &self,
        state: &mut InnerState,
        entries: impl IntoIterator<Item = (StorageKey, Trackable)>,
        reserve_hint: usize,
        deferred_deletes: &mut Vec<StorageKey>,
    ) {
        use hashbrown::hash_map::Entry;
        if reserve_hint > 0 {
            state.dictionary.reserve(reserve_hint);
        }
        for (key, trackable) in entries {
            log_watched_storage_event(
                "merge",
                "merge_tracked_items",
                &key,
                None,
                Some(trackable.state),
                Some(&trackable.item),
            );
            match trackable.state {
                TrackState::Added => {
                    let contract_id = key.id;
                    if let Some(ref cache) = self.hot_key_cache {
                        cache.invalidate(&key);
                    }
                    match Self::apply_add_in_state(state, key, trackable.item) {
                        Ok(()) => {
                            self.shared
                                .dictionary_non_empty
                                .store(true, Ordering::Release);
                            self.mark_pending_contract_write(contract_id);
                        }
                        Err(_) => warn!("attempted to add to read-only PersistenceDataCache"),
                    }
                }
                TrackState::Changed => {
                    let contract_id = key.id;
                    if let Some(ref cache) = self.hot_key_cache {
                        cache.invalidate(&key);
                    }
                    if Self::apply_update_in_state(state, key, trackable.item).is_ok() {
                        self.shared
                            .dictionary_non_empty
                            .store(true, Ordering::Release);
                        self.mark_pending_contract_write(contract_id);
                    }
                }
                TrackState::Deleted => {
                    if let Some(ref cache) = self.hot_key_cache {
                        cache.invalidate(&key);
                    }
                    if key.id == i32::MIN
                        && (!state.bulk_raw_writes.is_empty()
                            || !state.owned_raw_writes.is_empty()
                            || !state.singleton_raw_writes.is_empty())
                    {
                        key.with_serialized_bytes(|raw_key| state.evict_raw_key(raw_key));
                    }
                    let InnerState {
                        dictionary,
                        live_cells,
                        state_root_dict_prefix_mask,
                        ..
                    } = state;
                    match dictionary.entry(key) {
                        Entry::Occupied(mut occupied) => {
                            let prev_state = occupied.get().state;
                            match prev_state {
                                TrackState::Added => {
                                    let contract_id = occupied.key().id;
                                    if self.has_overlay_mirror_for(contract_id) {
                                        if contract_id == i32::MIN {
                                            *state_root_dict_prefix_mask |=
                                                Self::storage_key_raw_prefix_bit(occupied.key());
                                        }
                                        let removed_key = occupied.key().clone();
                                        let entry = occupied.get_mut();
                                        entry.item = StorageItem::default();
                                        entry.state = TrackState::NotFound;
                                        self.shared
                                            .dictionary_non_empty
                                            .store(true, Ordering::Release);
                                        if !live_cells.is_empty() {
                                            live_cells.remove(&removed_key);
                                        }
                                        log_watched_storage_event(
                                            "delete",
                                            "apply_delete_added",
                                            &removed_key,
                                            Some(prev_state),
                                            Some(TrackState::NotFound),
                                            None,
                                        );
                                    } else {
                                        let (removed_key, _) = occupied.remove_entry();
                                        if !live_cells.is_empty() {
                                            live_cells.remove(&removed_key);
                                        }
                                        log_watched_storage_event(
                                            "delete",
                                            "apply_delete_added",
                                            &removed_key,
                                            Some(prev_state),
                                            Some(TrackState::NotFound),
                                            None,
                                        );
                                    }
                                }
                                TrackState::Changed | TrackState::None => {
                                    let contract_id = occupied.key().id;
                                    if contract_id == i32::MIN {
                                        *state_root_dict_prefix_mask |=
                                            Self::storage_key_raw_prefix_bit(occupied.key());
                                    }
                                    let entry = occupied.get_mut();
                                    entry.item = StorageItem::default();
                                    entry.state = TrackState::Deleted;
                                    self.mark_pending_contract_write(contract_id);
                                    if !live_cells.is_empty() {
                                        let key = occupied.key().clone();
                                        live_cells.remove(&key);
                                    }
                                    log_watched_storage_event(
                                        "delete",
                                        "apply_delete_tracked",
                                        occupied.key(),
                                        Some(prev_state),
                                        Some(TrackState::Deleted),
                                        None,
                                    );
                                }
                                TrackState::Deleted => {
                                    log_watched_storage_event(
                                        "delete",
                                        "apply_delete_already_deleted",
                                        occupied.key(),
                                        Some(prev_state),
                                        Some(TrackState::Deleted),
                                        None,
                                    );
                                }
                                TrackState::NotFound => {}
                            }
                        }
                        Entry::Vacant(vacant) => {
                            deferred_deletes.push(vacant.into_key());
                        }
                    }
                }
                TrackState::None | TrackState::NotFound => {}
            }
        }
    }

    pub(super) fn merge_entries_batch(
        &self,
        entries: impl IntoIterator<Item = (StorageKey, Trackable)>,
        reserve_hint: usize,
    ) {
        self.refresh_if_store_changed();
        if self.read_only || self.has_on_update.load(Ordering::Acquire) {
            for (key, trackable) in entries {
                log_watched_storage_event(
                    "merge",
                    "merge_tracked_items",
                    &key,
                    None,
                    Some(trackable.state),
                    Some(&trackable.item),
                );
                match trackable.state {
                    TrackState::Added => self.add(key, trackable.item),
                    TrackState::Changed => self.update(key, trackable.item),
                    TrackState::Deleted => self.delete(&key),
                    TrackState::None | TrackState::NotFound => {}
                }
            }
            return;
        }

        let mut deferred_deletes: Vec<StorageKey> = Vec::new();
        {
            let mut state = self.shared.inner.write();
            if reserve_hint > 0 {
                state.dictionary.reserve(reserve_hint);
            }
            for (key, trackable) in entries {
                if !deferred_deletes.is_empty()
                    && matches!(trackable.state, TrackState::Added | TrackState::Changed)
                    && deferred_deletes.contains(&key)
                {
                    drop(state);
                    for pending_key in deferred_deletes.drain(..) {
                        self.apply_delete(&pending_key);
                    }
                    state = self.shared.inner.write();
                }
                self.merge_entries_into_locked_state(
                    &mut state,
                    std::iter::once((key, trackable)),
                    0,
                    &mut deferred_deletes,
                );
            }
        }

        for key in deferred_deletes {
            self.apply_delete(&key);
        }
    }

    /// Attempts to commit, returning an error when read-only.
    pub fn try_commit(&self) -> DataCacheResult {
        self.ensure_writable()?;
        self.commit_writable();
        Ok(())
    }

    #[inline]
    fn has_overlay_mirror_for(&self, contract_id: i32) -> bool {
        self.shared.overlay_mirrors_mask.load(Ordering::Acquire)
            & Self::overlay_mirror_bit(contract_id)
            != 0
    }

    pub(super) fn ensure_writable(&self) -> DataCacheResult {
        if self.read_only {
            Err(DataCacheError::ReadOnly)
        } else {
            Ok(())
        }
    }

    /// Adds an item to the cache.
    pub fn add(&self, key: StorageKey, value: StorageItem) {
        if self.try_add(key, value).is_err() {
            warn!("attempted to add to read-only PersistenceDataCache");
        }
    }

    fn add_writable(&self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        if let Some(ref cache) = self.hot_key_cache {
            cache.invalidate(&key);
        }

        let Some(hooks) = self
            .has_on_update
            .load(Ordering::Acquire)
            .then(|| self.on_update.get())
            .flatten()
        else {
            return self.apply_add(key, value);
        };

        let handlers: Vec<super::OnEntryDelegate> = hooks.read().clone();
        if handlers.is_empty() {
            self.apply_add(key, value)?;
        } else {
            let key_clone = key.clone();
            let value_clone = value.clone();
            self.apply_add(key, value)?;
            for handler in &handlers {
                handler(self, &key_clone, &value_clone);
            }
        }
        Ok(())
    }

    fn apply_add_in_state(
        state: &mut InnerState,
        key: StorageKey,
        value: StorageItem,
    ) -> DataCacheResult {
        let added_state = |prev_state| match prev_state {
            TrackState::Deleted => Ok(TrackState::Changed),
            TrackState::NotFound => Ok(TrackState::Added),
            TrackState::None | TrackState::Added | TrackState::Changed => {
                Err(DataCacheError::InvalidState(format!(
                    "Add is invalid for existing state {prev_state:?}"
                )))
            }
        };
        Self::apply_tracked_in_state(state, "add", "apply_add", key, value, added_state)
    }

    fn apply_add(&self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        let contract_id = key.id;
        let mut state = self.shared.inner.write();
        Self::apply_add_in_state(&mut state, key, value)?;
        self.shared
            .dictionary_non_empty
            .store(true, Ordering::Release);
        self.mark_pending_contract_write(contract_id);
        Ok(())
    }

    fn apply_tracked_in_state(
        state: &mut InnerState,
        operation: &'static str,
        origin: &'static str,
        key: StorageKey,
        value: StorageItem,
        next_state: impl Fn(TrackState) -> DataCacheResult<TrackState>,
    ) -> DataCacheResult {
        use hashbrown::hash_map::Entry;
        let has_raw = key.id == i32::MIN
            && (!state.bulk_raw_writes.is_empty()
                || !state.owned_raw_writes.is_empty()
                || !state.singleton_raw_writes.is_empty());
        let in_raw = has_raw && key.with_serialized_bytes(|raw_key| state.has_raw_key(raw_key));
        let InnerState {
            dictionary,
            live_cells,
            state_root_dict_prefix_mask,
            bulk_raw_writes,
            owned_raw_writes,
            singleton_raw_writes,
            raw_write_index,
        } = state;
        if key.id == i32::MIN {
            *state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(&key);
        }
        let evict_if_raw = |k: &StorageKey,
                            bulk: &mut RawWriteArena,
                            owned: &mut Vec<(Vec<u8>, Vec<u8>)>,
                            singletons: &mut Vec<(Vec<u8>, Vec<u8>)>,
                            index: &mut RwLock<RawWriteIndex>| {
            if in_raw {
                k.with_serialized_bytes(|raw_key| {
                    let mut evicted = false;
                    if !singletons.is_empty() {
                        let before = singletons.len();
                        singletons.retain(|(rk, _)| rk.as_slice() != raw_key);
                        evicted |= singletons.len() != before;
                    }
                    if !owned.is_empty() {
                        let before = owned.len();
                        owned.retain(|(rk, _)| rk.as_slice() != raw_key);
                        evicted |= owned.len() != before;
                    }
                    if !bulk.is_empty() {
                        evicted |= bulk.remove_key(raw_key);
                    }
                    if evicted {
                        index.get_mut().clear();
                    }
                });
            }
        };
        match dictionary.entry(key) {
            Entry::Occupied(mut occupied) => {
                let prev_state = if in_raw {
                    if occupied.get().state == TrackState::Added {
                        TrackState::Added
                    } else {
                        TrackState::Changed
                    }
                } else {
                    occupied.get().state
                };
                let new_state = next_state(prev_state)?;
                evict_if_raw(
                    occupied.key(),
                    bulk_raw_writes,
                    owned_raw_writes,
                    singleton_raw_writes,
                    raw_write_index,
                );
                if !live_cells.is_empty() {
                    if matches!(prev_state, TrackState::Deleted | TrackState::NotFound) {
                        live_cells.remove(occupied.key());
                    } else if let Some(cell) = live_cells.get(occupied.key()) {
                        *cell.write() = value.clone();
                    }
                }
                log_watched_storage_event(
                    operation,
                    origin,
                    occupied.key(),
                    Some(prev_state),
                    Some(new_state),
                    Some(&value),
                );
                let entry = occupied.get_mut();
                entry.item = value;
                entry.state = new_state;
            }
            Entry::Vacant(vacant) => {
                let prev_state = if in_raw {
                    TrackState::Changed
                } else {
                    TrackState::NotFound
                };
                let new_state = next_state(prev_state)?;
                evict_if_raw(
                    vacant.key(),
                    bulk_raw_writes,
                    owned_raw_writes,
                    singleton_raw_writes,
                    raw_write_index,
                );
                if !live_cells.is_empty() {
                    live_cells.remove(vacant.key());
                }
                log_watched_storage_event(
                    operation,
                    origin,
                    vacant.key(),
                    Some(prev_state),
                    Some(new_state),
                    Some(&value),
                );
                vacant.insert(Trackable::new(value, new_state));
            }
        }
        Ok(())
    }

    /// Updates an item in the cache.
    pub fn update(&self, key: StorageKey, value: StorageItem) {
        if self.try_update(key, value).is_err() {
            warn!("attempted to update read-only PersistenceDataCache");
        }
    }

    /// Updates a batch of entries without populating `hot_key_cache`.
    ///
    /// Invalidates stale entries in `hot_key_cache`, then stages every update
    /// into the write dictionary under one lock when no `on_update` hooks are
    /// registered.
    pub fn try_update_batch_uncached(
        &self,
        entries: Vec<(StorageKey, StorageItem)>,
    ) -> DataCacheResult {
        self.ensure_writable()?;
        if entries.is_empty() {
            return Ok(());
        }
        self.refresh_if_store_changed();

        if let Some(ref cache) = self.hot_key_cache {
            for (key, _) in &entries {
                cache.invalidate(key);
            }
        }

        let observer = self.current_access_observer();
        let observed_keys: Vec<StorageKey> = observer
            .as_ref()
            .map_or_default(|_| entries.iter().map(|(k, _)| k.clone()).collect());

        if self.has_on_update.load(Ordering::Acquire)
            && let Some(on_update) = self.on_update.get()
        {
            let handlers = on_update.read();
            if !handlers.is_empty() {
                let hooks: Vec<OnEntryDelegate> = handlers.iter().cloned().collect();
                drop(handlers);

                let notifications: Vec<(StorageKey, StorageItem)> = entries.clone();
                {
                    let mut state = self.shared.inner.write();
                    state.dictionary.reserve(entries.len());
                    for (key, value) in entries {
                        let contract_id = key.id;
                        if Self::apply_update_in_state(&mut state, key, value).is_ok() {
                            self.shared
                                .dictionary_non_empty
                                .store(true, Ordering::Release);
                            self.mark_pending_contract_write(contract_id);
                        }
                    }
                }
                for (key, value) in &notifications {
                    for handler in &hooks {
                        handler(self, key, value);
                    }
                }
                if let Some(observer) = observer {
                    for key in &observed_keys {
                        observer.on_write(key);
                    }
                }
                return Ok(());
            }
        }

        let mut state = self.shared.inner.write();
        state.dictionary.reserve(entries.len());
        for (key, value) in entries {
            let contract_id = key.id;
            if Self::apply_update_in_state(&mut state, key, value).is_ok() {
                self.shared
                    .dictionary_non_empty
                    .store(true, Ordering::Release);
                self.mark_pending_contract_write(contract_id);
            }
        }
        drop(state);
        if let Some(observer) = observer {
            for key in &observed_keys {
                observer.on_write(key);
            }
        }
        Ok(())
    }

    /// Stages a batch of native writes under one write lock when the cache has
    /// no read-side mirrors, update hooks, or access observer. Each entry carries
    /// whether the key existed before the write so `Added` vs `Changed` matches
    /// the individual `add`/`update` calls it replaces; otherwise it falls back
    /// to those calls with identical ordering and notifications.
    pub fn try_stage_batch_with_hints(
        &self,
        entries: Vec<(StorageKey, StorageItem, bool)>,
    ) -> DataCacheResult {
        self.ensure_writable()?;
        if entries.is_empty() {
            return Ok(());
        }
        self.refresh_if_store_changed();
        if self.has_on_update.load(Ordering::Acquire)
            || self.has_access_observer.load(Ordering::Acquire)
            || self.hot_key_cache.is_some()
        {
            for (key, value, existed) in entries {
                if existed {
                    self.try_update(key, value)?;
                } else {
                    self.try_add(key, value)?;
                }
            }
            return Ok(());
        }
        let mut state = self.shared.inner.write();
        state.dictionary.reserve(entries.len());
        for (key, value, existed) in entries {
            let contract_id = key.id;
            let result = if existed {
                Self::apply_update_in_state(&mut state, key, value)
            } else {
                Self::apply_add_in_state(&mut state, key, value)
            };
            result?;
            self.shared
                .dictionary_non_empty
                .store(true, Ordering::Release);
            self.mark_pending_contract_write(contract_id);
        }
        Ok(())
    }

    /// Probes the existing payload length for `key`, invokes `check_fee`, and
    /// applies the write in one lock when `key` is already in the dictionary.
    ///
    /// `check_fee` must not acquire locks on this cache.
    pub fn put_with_fee_check<E>(
        &self,
        key: StorageKey,
        value: StorageItem,
        check_fee: impl FnOnce(&StorageKey, Option<usize>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.refresh_if_store_changed();
        if self.read_only
            || self.has_on_update.load(Ordering::Acquire)
            || self.hot_key_cache.is_some()
            || key.id == i32::MIN
        {
            let existing_len = self.get_value_len_unobserved(&key);
            check_fee(&key, existing_len)?;
            if existing_len.is_some() {
                self.update(key, value);
            } else {
                self.add(key, value);
            }
            return Ok(());
        }

        let observer = self.current_access_observer();
        let contract_id = key.id;
        let notify_key = observer.as_ref().map(|_| key.clone());
        if !self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            let len = self.get_value_len_unobserved(&key);
            check_fee(&key, len)?;
            if len.is_some() {
                let _ = self.apply_update(key, value);
            } else {
                let _ = self.apply_add(key, value);
            }
            if let (Some(obs), Some(k)) = (observer, notify_key) {
                obs.on_write(&k);
            }
            return Ok(());
        }
        {
            use hashbrown::hash_map::Entry;
            let mut state = self.shared.inner.write();
            let InnerState {
                dictionary,
                live_cells,
                ..
            } = &mut *state;
            match dictionary.entry(key) {
                Entry::Occupied(mut occupied) => {
                    let prev_state = occupied.get().state;
                    let is_deleted =
                        matches!(prev_state, TrackState::Deleted | TrackState::NotFound);
                    let len = if is_deleted {
                        None
                    } else {
                        Some(occupied.get().item.value().len())
                    };
                    check_fee(occupied.key(), len)?;
                    let new_state = match prev_state {
                        TrackState::Added => TrackState::Added,
                        TrackState::Deleted => TrackState::Changed,
                        TrackState::NotFound => TrackState::Added,
                        TrackState::Changed | TrackState::None => TrackState::Changed,
                    };
                    let operation = if is_deleted { "add" } else { "update" };
                    let origin = if is_deleted {
                        "apply_add"
                    } else {
                        "apply_update"
                    };
                    if !live_cells.is_empty() {
                        if is_deleted {
                            live_cells.remove(occupied.key());
                        } else if let Some(cell) = live_cells.get(occupied.key()) {
                            *cell.write() = value.clone();
                        }
                    }
                    log_watched_storage_event(
                        operation,
                        origin,
                        occupied.key(),
                        Some(prev_state),
                        Some(new_state),
                        Some(&value),
                    );
                    let entry = occupied.get_mut();
                    entry.item = value;
                    entry.state = new_state;
                    self.shared
                        .dictionary_non_empty
                        .store(true, Ordering::Release);
                    self.mark_pending_contract_write(contract_id);
                    drop(state);
                    if let (Some(obs), Some(k)) = (observer, notify_key) {
                        obs.on_write(&k);
                    }
                    return Ok(());
                }
                Entry::Vacant(vacant) => {
                    let k = vacant.into_key();
                    drop(state);
                    let len = self.get_value_len_unobserved(&k);
                    check_fee(&k, len)?;
                    if len.is_some() {
                        let _ = self.apply_update(k, value);
                    } else {
                        let _ = self.apply_add(k, value);
                    }
                }
            }
        }
        if let (Some(obs), Some(k)) = (observer, notify_key) {
            obs.on_write(&k);
        }
        Ok(())
    }

    /// Fixed-size stack-array variant of [`try_stage_batch_with_hints`](Self::try_stage_batch_with_hints)
    /// for native writes. Avoids the per-call `Vec` that carries the entries into
    /// the cache while preserving identical ordering, `Added`/`Changed` track
    /// state, and fallback behavior.
    pub fn try_stage_array_with_hints<const N: usize>(
        &self,
        entries: [(StorageKey, StorageItem, bool); N],
    ) -> DataCacheResult {
        self.ensure_writable()?;
        if N == 0 {
            return Ok(());
        }
        self.refresh_if_store_changed();
        if self.has_on_update.load(Ordering::Acquire) {
            for (key, item, existed) in entries {
                if existed {
                    self.try_update(key, item)?;
                } else {
                    self.try_add(key, item)?;
                }
            }
            return Ok(());
        }
        if let Some(ref cache) = self.hot_key_cache {
            for (key, _, _) in &entries {
                cache.invalidate(key);
            }
        }
        let observer = self.current_access_observer();
        let mut written_keys = if observer.is_some() {
            Vec::with_capacity(N)
        } else {
            Vec::new()
        };
        let mut batch_err = None;
        {
            let mut state = self.shared.inner.write();
            state.dictionary.reserve(N);
            for (key, item, existed) in entries {
                let contract_id = key.id;
                let notify_key = observer.as_ref().map(|_| key.clone());
                let result = if existed {
                    Self::apply_update_in_state(&mut state, key, item)
                } else {
                    Self::apply_add_in_state(&mut state, key, item)
                };
                if let Err(err) = result {
                    batch_err = Some(err);
                    break;
                }
                if let Some(k) = notify_key {
                    written_keys.push(k);
                }
                self.shared
                    .dictionary_non_empty
                    .store(true, Ordering::Release);
                self.mark_pending_contract_write(contract_id);
            }
        }
        if let Some(obs) = observer {
            for key in &written_keys {
                obs.on_write(key);
            }
        }
        if let Some(err) = batch_err {
            return Err(err);
        }
        Ok(())
    }

    /// Attempts to patch a stored value in place without replacing the item or
    /// allocating a new value buffer.
    ///
    /// The `patch` closure receives the uniquely-owned raw value bytes and
    /// returns `true` when it modified them. On success the same state
    /// transitions, cache invalidations, pending-write marks and access
    /// observer notifications as [`Self::try_update`] are applied without the
    /// full value clone and dictionary entry replacement.
    ///
    /// Returns `false` without applying any change when the cache is read-only,
    /// update hooks are registered, live cells exist, the key is not a tracked
    /// `Added`/`Changed`/`None` entry, the item is constant or cached, the value
    /// buffer is shared, or `patch` declines.
    pub fn try_patch_value_in_place<F>(&self, key: &StorageKey, patch: F) -> bool
    where
        F: FnOnce(&mut Vec<u8>) -> bool,
    {
        if self.read_only || self.has_on_update.load(Ordering::Acquire) {
            return false;
        }
        self.refresh_if_store_changed();
        // Mirror `update_writable`: invalidate read-side caches before the
        // dictionary is mutated so no stale copy can serve the old bytes.
        if let Some(ref cache) = self.hot_key_cache {
            cache.invalidate(key);
        }
        let observer = self.current_access_observer();
        {
            let mut state = self.shared.inner.write();
            if key.id == i32::MIN
                && (!state.bulk_raw_writes.is_empty()
                    || !state.owned_raw_writes.is_empty()
                    || !state.singleton_raw_writes.is_empty())
                && key.with_serialized_bytes(|raw_key| state.has_raw_key(raw_key))
            {
                return false;
            }
            let InnerState {
                dictionary,
                live_cells,
                state_root_dict_prefix_mask,
                ..
            } = &mut *state;
            if !live_cells.is_empty() {
                return false;
            }
            let Some(entry) = dictionary.get_mut(key) else {
                return false;
            };
            let prev_state = entry.state;
            if !matches!(
                prev_state,
                TrackState::Added | TrackState::Changed | TrackState::None
            ) {
                return false;
            }
            let Some(bytes) = entry.item.try_value_mut_in_place() else {
                return false;
            };
            if !patch(bytes) {
                return false;
            }
            let new_state = match prev_state {
                TrackState::Added => TrackState::Added,
                _ => TrackState::Changed,
            };
            if key.id == i32::MIN {
                *state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(key);
            }
            log_watched_storage_event(
                "update",
                "apply_update",
                key,
                Some(prev_state),
                Some(new_state),
                Some(&entry.item),
            );
            entry.state = new_state;
            self.shared
                .dictionary_non_empty
                .store(true, Ordering::Release);
            self.mark_pending_contract_write(key.id);
        }
        if let Some(observer) = observer {
            observer.on_write(key);
        }
        true
    }

    fn update_writable(&self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        if let Some(ref cache) = self.hot_key_cache {
            cache.invalidate(&key);
        }

        let Some(hooks) = self
            .has_on_update
            .load(Ordering::Acquire)
            .then(|| self.on_update.get())
            .flatten()
        else {
            return self.apply_update(key, value);
        };

        let handlers: Vec<super::OnEntryDelegate> = hooks.read().clone();
        if handlers.is_empty() {
            self.apply_update(key, value)?;
        } else {
            let key_clone = key.clone();
            let value_clone = value.clone();
            self.apply_update(key, value)?;
            for handler in &handlers {
                handler(self, &key_clone, &value_clone);
            }
        }
        Ok(())
    }

    fn apply_update_in_state(
        state: &mut InnerState,
        key: StorageKey,
        value: StorageItem,
    ) -> DataCacheResult {
        // A tombstone that is re-populated modifies pre-existing data:
        // tracking it as `Added` would make a later delete cancel the
        // entry entirely and lose the tombstone.
        let updated_state = |prev_state| {
            Ok(match prev_state {
                TrackState::Added => TrackState::Added,
                TrackState::Changed
                | TrackState::None
                | TrackState::Deleted
                | TrackState::NotFound => TrackState::Changed,
            })
        };
        Self::apply_tracked_in_state(state, "update", "apply_update", key, value, updated_state)
    }

    fn apply_update(&self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        let contract_id = key.id;
        let mut state = self.shared.inner.write();
        Self::apply_update_in_state(&mut state, key, value)?;
        self.shared
            .dictionary_non_empty
            .store(true, Ordering::Release);
        self.mark_pending_contract_write(contract_id);
        Ok(())
    }

    /// Deletes an item from the cache.
    pub fn delete(&self, key: &StorageKey) {
        if self.try_delete(key).is_err() {
            warn!("attempted to delete from read-only PersistenceDataCache");
        }
    }

    fn delete_writable(&self, key: &StorageKey) {
        if let Some(ref cache) = self.hot_key_cache {
            cache.invalidate(key);
        }

        self.apply_delete(key);
    }

    pub(super) fn apply_delete(&self, key: &StorageKey) {
        use hashbrown::hash_map::Entry;

        let mut evicted_raw = false;
        {
            let mut state = self.shared.inner.write();
            if key.id == i32::MIN
                && (!state.bulk_raw_writes.is_empty()
                    || !state.owned_raw_writes.is_empty()
                    || !state.singleton_raw_writes.is_empty())
            {
                evicted_raw = key.with_serialized_bytes(|raw_key| state.evict_raw_key(raw_key));
                if evicted_raw && !state.live_cells.is_empty() {
                    state.live_cells.remove(key);
                }
            }
            let InnerState {
                dictionary,
                live_cells,
                state_root_dict_prefix_mask,
                ..
            } = &mut *state;
            match dictionary.entry(key.clone()) {
                Entry::Occupied(mut occupied) => {
                    let prev_state = occupied.get().state;
                    match prev_state {
                        TrackState::Added => {
                            let contract_id = occupied.key().id;
                            let removed_key = if self.has_overlay_mirror_for(contract_id) {
                                if contract_id == i32::MIN {
                                    *state_root_dict_prefix_mask |=
                                        Self::storage_key_raw_prefix_bit(occupied.key());
                                }
                                let removed_key = occupied.key().clone();
                                let entry = occupied.get_mut();
                                entry.item = StorageItem::default();
                                entry.state = TrackState::NotFound;
                                self.shared
                                    .dictionary_non_empty
                                    .store(true, Ordering::Release);
                                removed_key
                            } else {
                                let (removed_key, _) = occupied.remove_entry();
                                if dictionary.is_empty() {
                                    self.shared
                                        .dictionary_non_empty
                                        .store(false, Ordering::Release);
                                }
                                removed_key
                            };
                            if !live_cells.is_empty() {
                                live_cells.remove(&removed_key);
                            }
                            log_watched_storage_event(
                                "delete",
                                "apply_delete_added",
                                &removed_key,
                                Some(prev_state),
                                Some(TrackState::NotFound),
                                None,
                            );
                            return;
                        }
                        TrackState::Changed | TrackState::None => {
                            let contract_id = occupied.key().id;
                            if contract_id == i32::MIN {
                                *state_root_dict_prefix_mask |=
                                    Self::storage_key_raw_prefix_bit(occupied.key());
                            }
                            let entry = occupied.get_mut();
                            entry.item = StorageItem::default();
                            entry.state = TrackState::Deleted;
                            self.shared
                                .dictionary_non_empty
                                .store(true, Ordering::Release);
                            self.mark_pending_contract_write(contract_id);
                            if !live_cells.is_empty() {
                                live_cells.remove(key);
                            }
                            log_watched_storage_event(
                                "delete",
                                "apply_delete_tracked",
                                key,
                                Some(prev_state),
                                Some(TrackState::Deleted),
                                None,
                            );
                            return;
                        }
                        TrackState::Deleted => {
                            log_watched_storage_event(
                                "delete",
                                "apply_delete_already_deleted",
                                occupied.key(),
                                Some(prev_state),
                                Some(TrackState::Deleted),
                                None,
                            );
                            return;
                        }
                        TrackState::NotFound => {
                            return;
                        }
                    }
                }
                Entry::Vacant(_) => {}
            }
        }

        let store_item = if self.has_backing_get() {
            self.backing_get(key)
        } else if let Some(ref parent) = self.commit_parent {
            parent.get_unobserved(key)
        } else {
            None
        };
        if store_item.is_none() {
            if evicted_raw && let Some(ref cache) = self.hot_key_cache {
                cache.invalidate(key);
            }
            log_watched_storage_event(
                "delete",
                "apply_delete_not_found_skip",
                key,
                Some(TrackState::NotFound),
                None,
                None,
            );
            return;
        }

        let mut state = self.shared.inner.write();
        if key.id == i32::MIN
            && (!state.bulk_raw_writes.is_empty()
                || !state.owned_raw_writes.is_empty()
                || !state.singleton_raw_writes.is_empty())
        {
            key.with_serialized_bytes(|raw_key| state.evict_raw_key(raw_key));
        }
        if !state.live_cells.is_empty() {
            state.live_cells.remove(key);
        }
        let current_state = state.dictionary.get(key).map(|t| t.state);
        match current_state {
            Some(TrackState::Added) => {
                if self.has_overlay_mirror_for(key.id) {
                    if key.id == i32::MIN {
                        state.state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(key);
                    }
                    if let Some(entry) = state.dictionary.get_mut(key) {
                        entry.item = StorageItem::default();
                        entry.state = TrackState::NotFound;
                    }
                    self.shared
                        .dictionary_non_empty
                        .store(true, Ordering::Release);
                } else {
                    state.dictionary.remove(key);
                    if state.dictionary.is_empty() {
                        self.shared
                            .dictionary_non_empty
                            .store(false, Ordering::Release);
                    }
                }
                log_watched_storage_event(
                    "delete",
                    "apply_delete_not_found_added",
                    key,
                    Some(TrackState::NotFound),
                    Some(TrackState::NotFound),
                    store_item.as_ref(),
                );
            }
            Some(TrackState::NotFound) => {}
            Some(TrackState::Changed | TrackState::None) | None => {
                let contract_id = key.id;
                if contract_id == i32::MIN {
                    state.state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(key);
                }
                state.dictionary.insert(
                    key.clone(),
                    Trackable::new(StorageItem::default(), TrackState::Deleted),
                );
                self.shared
                    .dictionary_non_empty
                    .store(true, Ordering::Release);
                self.mark_pending_contract_write(contract_id);
                log_watched_storage_event(
                    "delete",
                    "apply_delete_not_found_emit",
                    key,
                    Some(TrackState::NotFound),
                    Some(TrackState::Deleted),
                    store_item.as_ref(),
                );
            }
            Some(TrackState::Deleted) => {
                log_watched_storage_event(
                    "delete",
                    "apply_delete_not_found_already_deleted",
                    key,
                    Some(TrackState::NotFound),
                    Some(TrackState::Deleted),
                    store_item.as_ref(),
                );
            }
        }
    }

    /// Records a deletion tombstone for `key` even on a detached cache that has
    /// no backing store reader (when the caller already verified existence in an
    /// external persistent store).
    pub fn try_delete_tombstone(&self, key: &StorageKey) -> DataCacheResult {
        if self.read_only {
            return Err(DataCacheError::ReadOnly);
        }
        self.refresh_if_store_changed();
        if self.has_backing_store() || self.commit_parent.is_some() {
            return self.try_delete(key);
        }
        let mut state = self.shared.inner.write();
        if key.id == i32::MIN
            && (!state.bulk_raw_writes.is_empty()
                || !state.owned_raw_writes.is_empty()
                || !state.singleton_raw_writes.is_empty())
        {
            key.with_serialized_bytes(|raw_key| state.evict_raw_key(raw_key));
        }
        if !state.live_cells.is_empty() {
            state.live_cells.remove(key);
        }
        let current_state = state.dictionary.get(key).map(|t| t.state);
        match current_state {
            Some(TrackState::Added) => {
                if self.has_overlay_mirror_for(key.id) {
                    if key.id == i32::MIN {
                        state.state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(key);
                    }
                    if let Some(entry) = state.dictionary.get_mut(key) {
                        entry.item = StorageItem::default();
                        entry.state = TrackState::NotFound;
                    }
                    self.shared
                        .dictionary_non_empty
                        .store(true, Ordering::Release);
                } else {
                    state.dictionary.remove(key);
                    if state.dictionary.is_empty() {
                        self.shared
                            .dictionary_non_empty
                            .store(false, Ordering::Release);
                    }
                }
            }
            Some(TrackState::Changed | TrackState::None) | None => {
                let contract_id = key.id;
                if contract_id == i32::MIN {
                    state.state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(key);
                }
                state.dictionary.insert(
                    key.clone(),
                    Trackable::new(StorageItem::default(), TrackState::Deleted),
                );
                self.shared
                    .dictionary_non_empty
                    .store(true, Ordering::Release);
                self.mark_pending_contract_write(contract_id);
            }
            Some(TrackState::Deleted | TrackState::NotFound) => {}
        }
        Ok(())
    }

    /// Records a deletion tombstone for `key` on a root store cache without
    /// issuing a backing-store point read first.
    ///
    /// On child overlays (`commit_parent.is_some()`), delegates to [`Self::try_delete`]
    /// to preserve nested delete-then-readd merge semantics.
    pub fn delete_unchecked(&self, key: StorageKey) -> DataCacheResult {
        if self.read_only {
            return Err(DataCacheError::ReadOnly);
        }
        self.refresh_if_store_changed();
        if self.commit_parent.is_some() {
            return self.try_delete(&key);
        }
        if let Some(ref hot) = self.hot_key_cache {
            hot.invalidate(&key);
        }
        let notify_key = if self.has_access_observer.load(Ordering::Relaxed) {
            Some(key.clone())
        } else {
            None
        };
        {
            let mut state = self.shared.inner.write();
            if key.id == i32::MIN
                && (!state.bulk_raw_writes.is_empty()
                    || !state.owned_raw_writes.is_empty()
                    || !state.singleton_raw_writes.is_empty())
            {
                key.with_serialized_bytes(|raw_key| state.evict_raw_key(raw_key));
            }
            if !state.live_cells.is_empty() {
                state.live_cells.remove(&key);
            }
            let current_state = state.dictionary.get(&key).map(|t| t.state);
            match current_state {
                Some(TrackState::Added) => {
                    if self.has_overlay_mirror_for(key.id) {
                        if key.id == i32::MIN {
                            state.state_root_dict_prefix_mask |=
                                Self::storage_key_raw_prefix_bit(&key);
                        }
                        if let Some(entry) = state.dictionary.get_mut(&key) {
                            entry.item = StorageItem::default();
                            entry.state = TrackState::NotFound;
                        }
                        self.shared
                            .dictionary_non_empty
                            .store(true, Ordering::Release);
                    } else {
                        state.dictionary.remove(&key);
                        if state.dictionary.is_empty() {
                            self.shared
                                .dictionary_non_empty
                                .store(false, Ordering::Release);
                        }
                    }
                }
                Some(TrackState::Deleted | TrackState::NotFound) => {}
                Some(TrackState::Changed | TrackState::None) | None => {
                    let contract_id = key.id;
                    if contract_id == i32::MIN {
                        state.state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(&key);
                    }
                    state.dictionary.insert(
                        key,
                        Trackable::new(StorageItem::default(), TrackState::Deleted),
                    );
                    self.shared
                        .dictionary_non_empty
                        .store(true, Ordering::Release);
                    self.mark_pending_contract_write(contract_id);
                }
            }
        }
        if let Some(k) = notify_key
            && let Some(obs) = self.current_access_observer()
        {
            obs.on_write(&k);
        }
        Ok(())
    }

    /// Commits tracked changes into the parent overlay (draining the local
    /// dictionary without cloning entries) or into a custom `commit_apply`.
    pub fn commit_and_drain(&self) -> DataCacheResult {
        self.ensure_writable()?;
        if !self.isolated_fork
            && let Some(ref parent) = self.commit_parent
        {
            parent.merge_from_child(self);
            return Ok(());
        }
        self.commit_writable();
        Ok(())
    }

    /// Commits changes to the underlying store.
    pub fn commit(&self) {
        if self.read_only {
            return;
        }
        self.commit_writable();
    }

    fn commit_writable(&self) {
        let migrate_raw_entry = |dictionary: &mut hashbrown::HashMap<
            StorageKey,
            Trackable,
            crate::persistence::data_cache::trackable::FastStorageHashBuilder,
        >,
                                 live_cells: &mut hashbrown::HashMap<
            StorageKey,
            LiveStorageItem,
            crate::persistence::data_cache::trackable::FastStorageHashBuilder,
        >,
                                 mirrors_out: &mut u64,
                                 dict_prefix_mask: &mut u64,
                                 raw_k: &[u8],
                                 raw_v: &[u8]| {
            let sk = StorageKey::from_bytes(raw_k);
            if let Some(ref cache) = self.hot_key_cache {
                cache.invalidate(&sk);
            }
            *mirrors_out |= Self::overlay_mirror_bit(sk.id);
            if sk.id == i32::MIN {
                *dict_prefix_mask |= Self::storage_key_raw_prefix_bit(&sk);
            }
            let item = StorageItem::from_slice(raw_v);
            if let Some(cell) = live_cells.get(&sk) {
                *cell.write() = item.clone();
            }
            dictionary.insert(sk, Trackable::new(item, TrackState::None));
        };
        let mut migrated_mirrors = 0u64;
        if !self.isolated_fork
            && let Some(ref parent) = self.commit_parent
        {
            let tracked = self.tracked_items();
            if !tracked.is_empty() {
                parent.merge_tracked_items(&tracked);
            }
            let (raw_mask, singleton_mask, raw_puts, owned_puts, singleton_puts) = {
                let mut state = self.shared.inner.write();
                let InnerState {
                    dictionary,
                    live_cells,
                    bulk_raw_writes,
                    owned_raw_writes,
                    singleton_raw_writes,
                    raw_write_index,
                    state_root_dict_prefix_mask,
                } = &mut *state;
                for (raw_k, raw_v) in bulk_raw_writes.iter() {
                    migrate_raw_entry(
                        dictionary,
                        live_cells,
                        &mut migrated_mirrors,
                        state_root_dict_prefix_mask,
                        raw_k,
                        raw_v,
                    );
                }
                for (raw_k, raw_v) in owned_raw_writes.iter() {
                    migrate_raw_entry(
                        dictionary,
                        live_cells,
                        &mut migrated_mirrors,
                        state_root_dict_prefix_mask,
                        raw_k,
                        raw_v,
                    );
                }
                for (raw_k, raw_v) in singleton_raw_writes.iter() {
                    migrate_raw_entry(
                        dictionary,
                        live_cells,
                        &mut migrated_mirrors,
                        state_root_dict_prefix_mask,
                        raw_k,
                        raw_v,
                    );
                }
                self.shared
                    .dictionary_non_empty
                    .store(!dictionary.is_empty(), Ordering::Release);
                if migrated_mirrors != 0 {
                    self.shared
                        .overlay_mirrors_mask
                        .fetch_or(migrated_mirrors, Ordering::Release);
                }
                let mask = self.shared.bulk_raw_prefix_mask.swap(0, Ordering::AcqRel);
                let singleton_mask = self
                    .shared
                    .singleton_raw_prefix_mask
                    .swap(0, Ordering::AcqRel);
                let puts = std::mem::take(bulk_raw_writes);
                let owned = std::mem::take(owned_raw_writes);
                let singletons = std::mem::take(singleton_raw_writes);
                raw_write_index.get_mut().clear();
                (mask, singleton_mask, puts, owned, singletons)
            };
            if !raw_puts.is_empty() {
                if parent.can_stage_bulk_raw_writes() {
                    parent.merge_bulk_raw_arena(raw_puts, raw_mask);
                } else {
                    let wrapped: Vec<(StorageKey, StorageItem)> = raw_puts
                        .iter()
                        .map(|(k, v)| {
                            (
                                StorageKey::from_bytes(k),
                                StorageItem::from_bytes(v.to_vec()),
                            )
                        })
                        .collect();
                    let _ = parent.try_update_batch_uncached(wrapped);
                }
            }
            if !owned_puts.is_empty() {
                if parent.can_stage_bulk_raw_writes() {
                    parent.merge_owned_raw_entries(owned_puts, raw_mask);
                } else {
                    let wrapped: Vec<(StorageKey, StorageItem)> = owned_puts
                        .into_iter()
                        .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                        .collect();
                    let _ = parent.try_update_batch_uncached(wrapped);
                }
            }
            if !singleton_puts.is_empty() {
                if parent.can_stage_bulk_raw_writes() {
                    parent.merge_singleton_raw_entries(singleton_puts, singleton_mask);
                } else {
                    let wrapped: Vec<(StorageKey, StorageItem)> = singleton_puts
                        .into_iter()
                        .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                        .collect();
                    let _ = parent.try_update_batch_uncached(wrapped);
                }
            }
        } else if let Some(apply) = &self.commit_apply {
            let mut tracked = self.tracked_items();
            let (raw_puts, owned_puts, singleton_puts) = {
                let mut state = self.shared.inner.write();
                let InnerState {
                    dictionary,
                    live_cells,
                    bulk_raw_writes,
                    owned_raw_writes,
                    singleton_raw_writes,
                    raw_write_index,
                    state_root_dict_prefix_mask,
                } = &mut *state;
                for (raw_k, raw_v) in bulk_raw_writes.iter() {
                    migrate_raw_entry(
                        dictionary,
                        live_cells,
                        &mut migrated_mirrors,
                        state_root_dict_prefix_mask,
                        raw_k,
                        raw_v,
                    );
                }
                for (raw_k, raw_v) in owned_raw_writes.iter() {
                    migrate_raw_entry(
                        dictionary,
                        live_cells,
                        &mut migrated_mirrors,
                        state_root_dict_prefix_mask,
                        raw_k,
                        raw_v,
                    );
                }
                for (raw_k, raw_v) in singleton_raw_writes.iter() {
                    migrate_raw_entry(
                        dictionary,
                        live_cells,
                        &mut migrated_mirrors,
                        state_root_dict_prefix_mask,
                        raw_k,
                        raw_v,
                    );
                }
                self.shared
                    .dictionary_non_empty
                    .store(!dictionary.is_empty(), Ordering::Release);
                if migrated_mirrors != 0 {
                    self.shared
                        .overlay_mirrors_mask
                        .fetch_or(migrated_mirrors, Ordering::Release);
                }
                self.shared.bulk_raw_prefix_mask.store(0, Ordering::Release);
                self.shared
                    .singleton_raw_prefix_mask
                    .store(0, Ordering::Release);
                raw_write_index.get_mut().clear();
                (
                    std::mem::take(bulk_raw_writes),
                    std::mem::take(owned_raw_writes),
                    std::mem::take(singleton_raw_writes),
                )
            };
            if !raw_puts.is_empty() || !owned_puts.is_empty() || !singleton_puts.is_empty() {
                tracked.reserve(raw_puts.len() + owned_puts.len() + singleton_puts.len());
                for (k, v) in raw_puts.iter() {
                    tracked.push((
                        StorageKey::from_bytes(k),
                        Trackable::new(StorageItem::from_bytes(v.to_vec()), TrackState::Added),
                    ));
                }
                for (k, v) in owned_puts {
                    tracked.push((
                        StorageKey::from_bytes(&k),
                        Trackable::new(StorageItem::from_bytes(v), TrackState::Added),
                    ));
                }
                for (k, v) in singleton_puts {
                    tracked.push((
                        StorageKey::from_bytes(&k),
                        Trackable::new(StorageItem::from_bytes(v), TrackState::Added),
                    ));
                }
            }
            if !tracked.is_empty() {
                apply(&tracked);
            }
        }

        let mut state = self.shared.inner.write();
        let InnerState {
            dictionary,
            live_cells,
            bulk_raw_writes,
            owned_raw_writes,
            singleton_raw_writes,
            raw_write_index,
            state_root_dict_prefix_mask,
        } = &mut *state;
        // The backing snapshot stays pinned to the pre-commit database. Keep
        // read-your-writes mirrors without labelling them as reads of that pin.
        let mut mirrors = migrated_mirrors;
        let existing = self.shared.overlay_mirrors_mask.load(Ordering::Relaxed);
        // Migrate raw write arenas into dictionary mirrors before clearing so
        // snapshot-backed caches keep read-your-writes consistency post-commit.
        for (raw_k, raw_v) in bulk_raw_writes.iter() {
            migrate_raw_entry(
                dictionary,
                live_cells,
                &mut mirrors,
                state_root_dict_prefix_mask,
                raw_k,
                raw_v,
            );
        }
        for (raw_k, raw_v) in owned_raw_writes.drain(..) {
            migrate_raw_entry(
                dictionary,
                live_cells,
                &mut mirrors,
                state_root_dict_prefix_mask,
                &raw_k,
                &raw_v,
            );
        }
        for (raw_k, raw_v) in singleton_raw_writes.drain(..) {
            migrate_raw_entry(
                dictionary,
                live_cells,
                &mut mirrors,
                state_root_dict_prefix_mask,
                &raw_k,
                &raw_v,
            );
        }
        bulk_raw_writes.clear();
        raw_write_index.get_mut().clear();
        *state_root_dict_prefix_mask = 0;
        dictionary.retain(|key, trackable| match trackable.state {
            TrackState::Added | TrackState::Changed => {
                mirrors |= Self::overlay_mirror_bit(key.id);
                if key.id == i32::MIN {
                    *state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(key);
                }
                trackable.state = TrackState::None;
                true
            }
            TrackState::Deleted => {
                mirrors |= Self::overlay_mirror_bit(key.id);
                if key.id == i32::MIN {
                    *state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(key);
                }
                trackable.state = TrackState::NotFound;
                true
            }
            TrackState::None | TrackState::NotFound
                if key.id == i32::MIN
                    && (existing | mirrors) & Self::overlay_mirror_bit(key.id) != 0 =>
            {
                *state_root_dict_prefix_mask |= Self::storage_key_raw_prefix_bit(key);
                true
            }
            TrackState::None | TrackState::NotFound => true,
        });
        if !live_cells.is_empty() {
            live_cells.retain(|key, _| {
                dictionary
                    .get(key)
                    .is_some_and(|entry| entry.state != TrackState::NotFound)
            });
        }
        self.shared
            .dictionary_non_empty
            .store(!dictionary.is_empty(), Ordering::Release);
        if mirrors != 0 {
            self.shared
                .overlay_mirrors_mask
                .fetch_or(mirrors, Ordering::Release);
        }
        self.shared.bulk_raw_prefix_mask.store(0, Ordering::Release);
        self.shared
            .singleton_raw_prefix_mask
            .store(0, Ordering::Release);
        self.shared
            .pending_native_writes_mask
            .store(0, Ordering::Release);
    }

    /// Resets the cache for reuse.
    pub fn reset(&self) {
        let mut state = self.shared.inner.write();
        state.dictionary.clear();
        state.live_cells.clear();
        state.bulk_raw_writes.clear();
        state.owned_raw_writes.clear();
        state.singleton_raw_writes.clear();
        state.raw_write_index.get_mut().clear();
        state.state_root_dict_prefix_mask = 0;
        self.shared.clear_dictionary_flags();
        self.shared.bulk_raw_prefix_mask.store(0, Ordering::Release);
        self.shared
            .singleton_raw_prefix_mask
            .store(0, Ordering::Release);
        drop(state);
        if let Some(ref cache) = self.hot_key_cache {
            cache.clear();
        }
    }

    /// Writes all modified entries directly to a byte store writer without intermediate cloning.
    pub fn apply_tracked_to_writer<W>(&self, writer: &mut W) -> crate::error::StorageResult<bool>
    where
        W: crate::persistence::write_store::WriteStore<Vec<u8>, Vec<u8>> + ?Sized,
    {
        let state = self.shared.inner.read();
        let mut any_written = false;
        for (key, trackable) in &state.dictionary {
            match trackable.state {
                TrackState::Added | TrackState::Changed => {
                    writer.put(key.to_array(), trackable.item.to_value())?;
                    any_written = true;
                }
                TrackState::Deleted => {
                    writer.delete(key.to_array())?;
                    any_written = true;
                }
                TrackState::None | TrackState::NotFound => {}
            }
        }
        for (key, value) in state.bulk_raw_writes.iter() {
            writer.put(key.to_vec(), value.to_vec())?;
            any_written = true;
        }
        for (key, value) in &state.owned_raw_writes {
            writer.put(key.clone(), value.clone())?;
            any_written = true;
        }
        for (key, value) in &state.singleton_raw_writes {
            writer.put(key.clone(), value.clone())?;
            any_written = true;
        }
        Ok(any_written)
    }
}
