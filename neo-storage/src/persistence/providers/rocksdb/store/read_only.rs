use super::*;
impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for RocksDbStore {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        // Check read cache first
        // Note: Vec<u8> doesn't implement StorageKey, so we skip caching for raw bytes
        match self.db.get(key) {
            Ok(value) => value,
            Err(err) => fail_fast_read("get", &err),
        }
    }

    fn try_multi_get(&self, keys: &[Vec<u8>]) -> Vec<Option<Vec<u8>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if keys.len() == 1 {
            return vec![self.try_get(&keys[0])];
        }
        if let Some(cf) = self.db.cf_handle(rocksdb::DEFAULT_COLUMN_FAMILY_NAME) {
            let mut opts = rocksdb::ReadOptions::default();
            opts.set_verify_checksums(self.read_ahead_config.verify_checksums);
            opts.fill_cache(self.read_ahead_config.fill_cache);
            opts.set_pin_data(true);

            let mut order: Vec<usize> = (0..keys.len()).collect();
            order.sort_unstable_by(|&a, &b| keys[a].cmp(&keys[b]));
            let fetched = self.db.batched_multi_get_cf_opt(
                &cf,
                order.iter().map(|&idx| keys[idx].as_slice()),
                true,
                &opts,
            );
            let mut results = vec![None; keys.len()];
            for (idx, res) in order.into_iter().zip(fetched) {
                results[idx] = match res {
                    Ok(Some(value)) => Some(value.as_ref().to_vec()),
                    Ok(None) => None,
                    Err(err) => fail_fast_read("multi_get", &err),
                };
            }
            return results;
        }
        self.db
            .multi_get(keys)
            .into_iter()
            .map(|res| match res {
                Ok(value) => value,
                Err(err) => fail_fast_read("multi_get", &err),
            })
            .collect()
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        scan_rows(
            self.db.as_ref(),
            None,
            key_prefix.map(Vec::as_slice),
            direction,
            &self.read_ahead_config,
            "iterator",
        )
    }

    fn find_backward_from(
        &self,
        key_prefix: Option<&Vec<u8>>,
        upper_bound_prefix: &Vec<u8>,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let Some(iterator) = provider::reverse_bounded_prefix_iterator(
            self.db.as_ref(),
            None,
            key_prefix.map(Vec::as_slice),
            upper_bound_prefix.as_slice(),
            &self.read_ahead_config,
        ) else {
            return Box::new(std::iter::empty());
        };
        Box::new(iterator.map(|res| match res {
            Ok((key, value)) => (key.to_vec(), value.to_vec()),
            Err(err) => fail_fast_read("iterator", &err),
        }))
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for RocksDbStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        // Capture the generation before the value is read. A cache fill may
        // only publish it while this generation is still current.
        let generation = self.read_cache_generation();

        // Check read cache first (bloom filter will be checked inside).
        if let Some(ref cache) = self.read_cache {
            let _gate = self.cache_gate.read();
            if let Some(item) = cache.get(key) {
                return Some(item);
            }
        }

        let result = key.with_serialized_bytes(|raw| match self.db.get_pinned(raw) {
            Ok(Some(bytes)) => Some(StorageItem::from_bytes(bytes.as_ref().to_vec())),
            Ok(None) => None,
            Err(err) => fail_fast_read("get", &err),
        });

        if let Some(item) = &result {
            self.fill_read_cache(key, item, generation);
        }

        result
    }

    fn try_multi_get(&self, keys: &[StorageKey]) -> Vec<Option<StorageItem>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if keys.len() == 1 {
            return vec![self.try_get(&keys[0])];
        }

        let generation = self.read_cache_generation();
        let mut results = vec![None; keys.len()];
        let mut miss_indices = Vec::new();
        let mut miss_raw_keys = Vec::new();

        if let Some(ref cache) = self.read_cache {
            let _gate = self.cache_gate.read();
            for (idx, key) in keys.iter().enumerate() {
                if let Some(item) = cache.get(key) {
                    results[idx] = Some(item);
                } else {
                    miss_indices.push(idx);
                    miss_raw_keys.push(key.to_array());
                }
            }
        } else {
            miss_indices.extend(0..keys.len());
            miss_raw_keys.extend(keys.iter().map(StorageKey::to_array));
        }

        if miss_raw_keys.is_empty() {
            return results;
        }

        if let Some(cf) = self.db.cf_handle(rocksdb::DEFAULT_COLUMN_FAMILY_NAME) {
            let mut opts = rocksdb::ReadOptions::default();
            opts.set_verify_checksums(self.read_ahead_config.verify_checksums);
            opts.fill_cache(self.read_ahead_config.fill_cache);
            opts.set_pin_data(true);

            let mut order: Vec<usize> = (0..miss_raw_keys.len()).collect();
            order.sort_unstable_by(|&a, &b| miss_raw_keys[a].cmp(&miss_raw_keys[b]));
            let fetched = self.db.batched_multi_get_cf_opt(
                &cf,
                order.iter().map(|&pos| miss_raw_keys[pos].as_slice()),
                true,
                &opts,
            );
            for (pos, res) in order.into_iter().zip(fetched) {
                let idx = miss_indices[pos];
                let value = match res {
                    Ok(Some(bytes)) => Some(StorageItem::from_bytes(bytes.as_ref().to_vec())),
                    Ok(None) => None,
                    Err(err) => fail_fast_read("multi_get", &err),
                };
                if let Some(item) = &value {
                    self.fill_read_cache(&keys[idx], item, generation);
                }
                results[idx] = value;
            }
        } else {
            let fetched = self.db.multi_get(&miss_raw_keys);
            for (idx, res) in miss_indices.into_iter().zip(fetched) {
                let value = match res {
                    Ok(Some(bytes)) => Some(StorageItem::from_bytes(bytes)),
                    Ok(None) => None,
                    Err(err) => fail_fast_read("multi_get", &err),
                };
                if let Some(item) = &value {
                    self.fill_read_cache(&keys[idx], item, generation);
                }
                results[idx] = value;
            }
        }

        results
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(StorageKey::to_array);

        // Capture the generation before iterating so a scan that raced a commit
        // cannot publish pre-commit rows into the shared cache.
        let generation = self.read_cache_generation();
        let read_cache = self.read_cache.clone();
        let gate = Arc::clone(&self.cache_gate);
        let cache_generation = Arc::clone(&self.cache_generation);
        let rows = scan_rows(
            self.db.as_ref(),
            None,
            prefix_bytes.as_deref(),
            direction,
            &self.read_ahead_config,
            "iterator",
        );

        Box::new(rows.map(move |(key_vec, value)| {
            let storage_key = StorageKey::from_bytes(&key_vec);
            let storage_item = StorageItem::from_bytes(value);
            fill_read_cache_if_current(
                read_cache.as_deref(),
                &gate,
                &cache_generation,
                generation,
                &storage_key,
                &storage_item,
            );
            (storage_key, storage_item)
        }))
    }
}

impl ReadOnlyStore for RocksDbStore {
    /// Bounded prefix scan used by speculative readers.
    ///
    /// Unlike [`ReadOnlyStoreGeneric::find`] this never builds an unbounded
    /// result set: iteration stops at `limit` rows and at the namespace
    /// boundary, so a prefetch over a large prefix costs one iterator seek plus
    /// at most `limit` row reads.
    fn seek_limited(
        &self,
        key_prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Vec<(StorageKey, StorageItem)> {
        if limit == 0 {
            return Vec::new();
        }

        let prefix_bytes = key_prefix.map(StorageKey::to_array);
        let cursor_bytes = start.map(StorageKey::to_array);

        let mut entries = Vec::with_capacity(limit.min(64));
        let push = |key_vec: Vec<u8>, value: Vec<u8>, entries: &mut Vec<_>| {
            if let Some(prefix) = prefix_bytes.as_deref()
                && !key_vec.starts_with(prefix)
            {
                return false;
            }
            let storage_key = StorageKey::from_bytes(&key_vec);
            if let Some(cursor) = cursor_bytes.as_deref() {
                let outside = match direction {
                    SeekDirection::Forward => key_vec.as_slice() <= cursor,
                    SeekDirection::Backward => key_vec.as_slice() >= cursor,
                };
                if outside {
                    return true;
                }
            }
            entries.push((storage_key, StorageItem::from_bytes(value)));
            true
        };

        match direction {
            SeekDirection::Forward => {
                if let (Some(prefix), Some(cursor)) =
                    (prefix_bytes.as_deref(), cursor_bytes.as_deref())
                    && provider::prefix_successor(prefix)
                        .is_some_and(|upper| cursor >= upper.as_slice())
                {
                    return Vec::new();
                }
                let seek = match (prefix_bytes.as_deref(), cursor_bytes.as_deref()) {
                    (Some(prefix), Some(cursor)) if cursor > prefix => cursor,
                    (Some(prefix), _) => prefix,
                    (None, Some(cursor)) => cursor,
                    (None, None) => &[],
                };
                for res in self.iterator_from(seek, SeekDirection::Forward) {
                    let (key, value) = match res {
                        Ok(entry) => entry,
                        Err(err) => fail_fast_read("iterator", &err),
                    };
                    if !push(key.to_vec(), value.to_vec(), &mut entries) {
                        break;
                    }
                    if entries.len() == limit {
                        break;
                    }
                }
            }
            SeekDirection::Backward => {
                if let (Some(prefix), Some(cursor)) =
                    (prefix_bytes.as_deref(), cursor_bytes.as_deref())
                    && cursor <= prefix
                {
                    return Vec::new();
                }
                let from = match (prefix_bytes.as_deref(), cursor_bytes.as_deref()) {
                    (Some(prefix), Some(cursor))
                        if provider::prefix_successor(prefix)
                            .is_some_and(|upper| cursor >= upper.as_slice()) =>
                    {
                        None
                    }
                    (_, cursor) => cursor,
                };
                let iter = provider::reverse_prefix_iterator_from(
                    self.db.as_ref(),
                    None,
                    prefix_bytes.as_deref().unwrap_or(&[]),
                    from,
                    &self.read_ahead_config,
                );
                for res in iter {
                    let (key, value) = match res {
                        Ok(entry) => entry,
                        Err(err) => fail_fast_read("iterator", &err),
                    };
                    if !push(key.to_vec(), value.to_vec(), &mut entries) {
                        break;
                    }
                    if entries.len() == limit {
                        break;
                    }
                }
            }
        }

        entries
    }
}
