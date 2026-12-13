use super::*;

pub(super) struct EmptyBlockProfileGuard {
    previous: bool,
}

impl EmptyBlockProfileGuard {
    pub(super) fn new(empty: bool) -> Self {
        let previous = PROFILE_EMPTY_BLOCK.with(|current| current.replace(empty));
        Self { previous }
    }
}

impl Drop for EmptyBlockProfileGuard {
    fn drop(&mut self) {
        PROFILE_EMPTY_BLOCK.with(|current| current.set(self.previous));
    }
}

/// A cumulative uncommitted overlay shared only by a bounded run of
/// transaction-free blocks.
///
/// Each logical block runs against a fresh `clone_cache()` child of the
/// cumulative overlay so `get()` and `find()` both observe all prior adds,
/// updates, and deletions in the batch without calling `commit()` on the overlay
/// itself. No database write occurs until `finish`, which commits the single
/// underlying `StoreTransaction` in one physical batch. Dropping this object
/// before `finish` writes nothing.
pub(super) struct EmptyBlockWriteBack {
    transaction: Mutex<Option<StoreTransaction>>,
    cumulative: Arc<PersistenceDataCache>,
    committed_blocks: AtomicU64,
    expected_blocks: usize,
}

impl EmptyBlockWriteBack {
    pub(super) fn new(
        store: Arc<dyn Store>,
        commit_profiler: Option<Arc<dyn StoreCommitProfiler>>,
        expected_blocks: usize,
    ) -> Self {
        let config = DataCacheConfig {
            track_reads_in_write_cache: true,
            enable_read_cache: false,
            ..Default::default()
        };
        let mut transaction = StoreTransaction::from_snapshot_with_config(store.snapshot(), config);
        transaction.set_commit_profiler(commit_profiler);
        let cumulative = Arc::new(transaction.cache().data_cache().clone());
        Self {
            transaction: Mutex::new(Some(transaction)),
            cumulative,
            committed_blocks: AtomicU64::new(0),
            expected_blocks,
        }
    }

    pub(super) fn open_logical_snapshot(&self) -> Arc<PersistenceDataCache> {
        Arc::new(self.cumulative.clone_cache_from_arc())
    }

    pub(super) fn commit_logical_block(
        &self,
        block_snapshot: &PersistenceDataCache,
    ) -> Result<(), String> {
        self.cumulative.merge_from_child(block_snapshot);
        if block_snapshot.has_pending_changes() {
            return Err("logical empty-block commit left pending changes".to_string());
        }
        self.committed_blocks.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn finish(self) -> Result<(), String> {
        let committed = self.committed_blocks.load(Ordering::Relaxed);
        if committed != self.expected_blocks as u64 {
            return Err(format!(
                "empty-block batch committed {committed} logical blocks; expected {}",
                self.expected_blocks
            ));
        }

        let transaction = self
            .transaction
            .into_inner()
            .ok_or_else(|| "empty-block physical transaction was already consumed".to_string())?;
        transaction.commit().map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::persistence::SeekDirection;
    use neo_storage::persistence::providers::MemoryStore;
    use neo_storage::{StorageItem, StorageKey};

    #[test]
    fn empty_block_write_back_preserves_adds_and_deletions_for_find_and_get() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let deleted_key = StorageKey::new(-7, vec![0x01, 0x01]);
        let added_key = StorageKey::new(-7, vec![0x01, 0x02]);
        let modified_key = StorageKey::new(-7, vec![0x01, 0x03]);
        let prefix = StorageKey::new(-7, vec![0x01]);

        {
            let mut tx = StoreTransaction::from_store(Arc::clone(&store), false);
            tx.cache_mut()
                .add(deleted_key.clone(), StorageItem::from_bytes(vec![1]));
            tx.cache_mut()
                .add(modified_key.clone(), StorageItem::from_bytes(vec![2]));
            tx.commit().expect("seed store");
        }

        let batch = EmptyBlockWriteBack::new(Arc::clone(&store), None, 2);

        // Logical block 1: adds `added_key`, updates `modified_key`, deletes `deleted_key`.
        let block1 = batch.open_logical_snapshot();
        block1.add(added_key.clone(), StorageItem::from_bytes(vec![3]));
        block1.update(modified_key.clone(), StorageItem::from_bytes(vec![4]));
        block1.delete(&deleted_key);
        batch.commit_logical_block(&block1).expect("commit block 1");

        // Logical block 2: `find()` and `get()` must observe block 1's adds, updates, and deletions.
        let block2 = batch.open_logical_snapshot();
        let found: Vec<(StorageKey, Vec<u8>)> = block2
            .find(Some(&prefix), SeekDirection::Forward)
            .map(|(k, v)| (k, v.value_bytes().into_owned()))
            .collect();
        assert_eq!(
            found,
            vec![
                (added_key.clone(), vec![3]),
                (modified_key.clone(), vec![4]),
            ],
            "find() in block 2 must see added/updated keys and must not resurrect deleted keys"
        );
        assert!(block2.get(&deleted_key).is_none());
        batch.commit_logical_block(&block2).expect("commit block 2");

        // Pre-finish physical store must still be untouched.
        let pre_finish = store.snapshot();
        assert!(pre_finish.try_get(&added_key.to_array()).is_none());
        assert!(pre_finish.try_get(&deleted_key.to_array()).is_some());

        batch.finish().expect("finish batch");

        let post_finish = store.snapshot();
        assert_eq!(post_finish.try_get(&added_key.to_array()), Some(vec![3]));
        assert_eq!(post_finish.try_get(&modified_key.to_array()), Some(vec![4]));
        assert!(post_finish.try_get(&deleted_key.to_array()).is_none());
    }

    #[test]
    fn dropping_empty_block_write_back_without_finish_writes_nothing() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let added_key = StorageKey::new(-7, vec![0x09, 0x01]);
        let batch = EmptyBlockWriteBack::new(Arc::clone(&store), None, 2);
        let block1 = batch.open_logical_snapshot();
        block1.add(added_key.clone(), StorageItem::from_bytes(vec![9]));
        batch.commit_logical_block(&block1).expect("commit block 1");
        drop(batch);

        assert!(store.snapshot().try_get(&added_key.to_array()).is_none());
    }
}
