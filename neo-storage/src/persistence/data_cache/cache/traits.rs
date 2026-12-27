use super::*;
impl PersistenceDataCache {
    fn seek_limited_unobserved(
        &self,
        key_prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Vec<(StorageKey, StorageItem)> {
        if limit == 0 {
            return Vec::new();
        }
        self.refresh_if_store_changed();

        let prefix_bytes = key_prefix.map(StorageKey::as_bytes);
        let inside_cursor = |key: &StorageKey| match direction {
            SeekDirection::Forward => start
                .is_none_or(|cursor| key.compare_serialized(cursor) == std::cmp::Ordering::Greater),
            SeekDirection::Backward => start
                .is_none_or(|cursor| key.compare_serialized(cursor) == std::cmp::Ordering::Less),
        };

        let mut deleted_keys = hashbrown::HashSet::new();
        let mut overlay_live = Vec::new();
        {
            let state = self.shared.inner.read();
            let mirrors = self.shared.overlay_mirrors_mask.load(Ordering::Relaxed);
            for (key, trackable) in &state.dictionary {
                if !key_matches_prefix(key, prefix_bytes.as_deref()) || !inside_cursor(key) {
                    continue;
                }
                match overlay_item(key, trackable, mirrors) {
                    Some(Some(item)) => overlay_live.push((key.clone(), item)),
                    Some(None) => {
                        deleted_keys.insert(key.clone());
                    }
                    None => {}
                }
            }
            // Keep only this page's raw candidates. They come after dictionary
            // writes, so insertion into the final map also resolves overrides.
            if let Some(raw) = state.raw_state_rows(prefix_bytes.as_deref()) {
                let mut page = BTreeMap::new();
                for (key, value) in raw {
                    if let Some(cursor) = start {
                        let cmp = cursor.compare_serialized_bytes(key);
                        if match direction {
                            SeekDirection::Forward => !cmp.is_lt(),
                            SeekDirection::Backward => !cmp.is_gt(),
                        } {
                            continue;
                        }
                    }
                    page.insert(key, value);
                    if page.len() > limit {
                        match direction {
                            SeekDirection::Forward => page.pop_last(),
                            SeekDirection::Backward => page.pop_first(),
                        };
                    }
                }
                overlay_live.extend(page.into_iter().map(|(key, value)| {
                    (StorageKey::from_bytes(key), StorageItem::from_slice(value))
                }));
            }
        }

        let mut merged: BTreeMap<StorageKey, StorageItem> = BTreeMap::new();
        if self.has_backing_seek() {
            if deleted_keys.is_empty() {
                for (key, item) in self
                    .backing_seek(key_prefix, start, direction, limit)
                    .unwrap_or_default()
                {
                    merged.insert(key, item);
                }
            } else {
                let mut cursor = start.cloned();
                loop {
                    let batch = self
                        .backing_seek(key_prefix, cursor.as_ref(), direction, limit)
                        .unwrap_or_default();
                    if batch.is_empty() {
                        break;
                    }
                    let batch_len = batch.len();
                    let next_cursor = match direction {
                        SeekDirection::Forward => batch
                            .iter()
                            .map(|(key, _)| key)
                            .max_by(|a, b| a.compare_serialized(b))
                            .cloned(),
                        SeekDirection::Backward => batch
                            .iter()
                            .map(|(key, _)| key)
                            .min_by(|a, b| a.compare_serialized(b))
                            .cloned(),
                    };
                    for (key, item) in batch {
                        if !deleted_keys.contains(&key) {
                            merged.insert(key, item);
                        }
                    }
                    if merged.len() >= limit || batch_len < limit || next_cursor == cursor {
                        break;
                    }
                    cursor = next_cursor;
                }
            }
        } else if let Some(rows) = self.backing_find(key_prefix, direction) {
            for (key, item) in rows
                .into_iter()
                .filter(|(key, _)| {
                    key_matches_prefix(key, prefix_bytes.as_deref())
                        && inside_cursor(key)
                        && !deleted_keys.contains(key)
                })
                .take(limit)
            {
                merged.insert(key, item);
            }
        } else if let Some(ref parent) = self.commit_parent {
            if deleted_keys.is_empty() {
                for (key, item) in
                    parent.seek_limited_unobserved(key_prefix, start, direction, limit)
                {
                    merged.insert(key, item);
                }
            } else {
                let mut cursor = start.cloned();
                loop {
                    let batch = parent.seek_limited_unobserved(
                        key_prefix,
                        cursor.as_ref(),
                        direction,
                        limit,
                    );
                    if batch.is_empty() {
                        break;
                    }
                    let batch_len = batch.len();
                    let next_cursor = match direction {
                        SeekDirection::Forward => batch
                            .iter()
                            .map(|(key, _)| key)
                            .max_by(|a, b| a.compare_serialized(b))
                            .cloned(),
                        SeekDirection::Backward => batch
                            .iter()
                            .map(|(key, _)| key)
                            .min_by(|a, b| a.compare_serialized(b))
                            .cloned(),
                    };
                    for (key, item) in batch {
                        if !deleted_keys.contains(&key) {
                            merged.insert(key, item);
                        }
                    }
                    if merged.len() >= limit || batch_len < limit || next_cursor == cursor {
                        break;
                    }
                    cursor = next_cursor;
                }
            }
        }

        for (key, item) in overlay_live {
            merged.insert(key, item);
        }

        // Keep unprefixed and short-prefix (< 4B) scans in C# byte order, consistent with `find`.
        if prefix_bytes.as_deref().is_none_or(|p| p.len() < 4) {
            let mut entries: Vec<_> = merged.into_iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.compare_serialized(b));
            match direction {
                SeekDirection::Forward => entries.into_iter().take(limit).collect(),
                SeekDirection::Backward => entries.into_iter().rev().take(limit).collect(),
            }
        } else {
            match direction {
                SeekDirection::Forward => merged.into_iter().take(limit).collect(),
                SeekDirection::Backward => merged.into_iter().rev().take(limit).collect(),
            }
        }
    }
}

impl ReadOnlyStore for PersistenceDataCache {
    /// Overlay-first bounded scan.
    ///
    /// Backing rows are read through the bounded seek when one is installed, so
    /// the scan never materialises a prefix range larger than `limit`. Local
    /// writes and tombstones are then applied on top, which keeps this call
    /// consistent with [`Self::find`] without multiplying the read cost.
    fn seek_limited(
        &self,
        key_prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Vec<(StorageKey, StorageItem)> {
        let result = self.seek_limited_unobserved(key_prefix, start, direction, limit);
        self.notify_observed_find(key_prefix, &result);
        result
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for PersistenceDataCache {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        self.get(key)
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.find(key_prefix, direction)
    }

    fn store_token(&self) -> usize {
        self.store_token
    }
}
