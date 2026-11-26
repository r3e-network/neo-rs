use super::*;

#[test]
fn property_bytes_reads_the_value_not_the_parenthesised_key() {
    // Real shape of `rocksdb.aggregated-table-properties`: one `; `-separated
    // list of `# name=value` pairs, where the index entry carries digits in
    // its own name.
    let properties = "# data blocks=20; # entries=5120; # data block size=2097152; \
             # index block size (user-key? 1, delta-value? 1)=1234; # filter block size=256;";

    assert_eq!(property_bytes(properties, "data block size"), Some(2097152));
    assert_eq!(
        property_bytes(properties, "index block size"),
        Some(1234),
        "the digits inside `(user-key? 1, ...)` must not be mistaken for the size"
    );
    assert_eq!(property_bytes(properties, "filter block size"), Some(256));
    assert_eq!(property_bytes(properties, "top-level index size"), None);
}

#[test]
fn committed_snapshot_invalidates_latest_state_read_cache() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("cache-commit"),
        ..StorageConfig::default()
    };
    let mut store = RocksDbStore::open(
        &config,
        WriteBatchConfig::default(),
        &Some(ReadCacheConfig::default()),
        false,
        false,
    )
    .unwrap();
    store.enable_read_cache(ReadCacheConfig::default());
    let key = StorageKey::new(1, b"current".to_vec());

    let mut initial = store.snapshot();
    Arc::get_mut(&mut initial)
        .unwrap()
        .put(key.to_array(), b"old".to_vec())
        .unwrap();
    Arc::get_mut(&mut initial).unwrap().try_commit().unwrap();
    assert_eq!(store.try_get(&key).unwrap().value_bytes().as_ref(), b"old");

    let mut pending = store.snapshot();
    Arc::get_mut(&mut pending)
        .unwrap()
        .put(key.to_array(), b"new".to_vec())
        .unwrap();
    // Staging a write must not expose it or evict the valid committed value.
    assert_eq!(store.try_get(&key).unwrap().value_bytes().as_ref(), b"old");
    Arc::get_mut(&mut pending).unwrap().try_commit().unwrap();
    assert_eq!(store.try_get(&key).unwrap().value_bytes().as_ref(), b"new");
}

#[derive(Default)]
struct RecordingProfiler(Mutex<Vec<StoreCommitStage>>);

impl StoreCommitProfiler for RecordingProfiler {
    fn record(&self, stage: StoreCommitStage, _elapsed: std::time::Duration) {
        self.0.lock().push(stage);
    }
}

#[test]
fn store_cache_profiling_observes_commit_without_changing_data() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("commit-profile"),
        ..StorageConfig::default()
    };
    let store = RocksDbStore::open(
        &config,
        WriteBatchConfig::default(),
        &Some(ReadCacheConfig::default()),
        false,
        false,
    )
    .unwrap();
    let store: Arc<dyn Store> = Arc::new(store);
    let profiler = Arc::new(RecordingProfiler::default());
    let mut cache = crate::persistence::StoreCache::new(Arc::clone(&store));
    cache.set_commit_profiler(Some(profiler.clone()));
    let first = StorageKey::new(1, b"first".to_vec());
    cache.add(first.clone(), StorageItem::from_bytes(b"one".to_vec()));

    cache.try_commit().unwrap();

    assert_eq!(
        store.try_get(&first).unwrap().value_bytes().as_ref(),
        b"one"
    );
    assert_eq!(
        profiler.0.lock().as_slice(),
        &[
            StoreCommitStage::WriterSnapshotOpen,
            StoreCommitStage::ChangeApplication,
            StoreCommitStage::WriteBatchBuild,
            StoreCommitStage::DatabaseWrite,
            StoreCommitStage::CacheInvalidation,
        ]
    );

    profiler.0.lock().clear();
    cache.set_commit_profiler(None);
    let second = StorageKey::new(1, b"second".to_vec());
    cache.add(second.clone(), StorageItem::from_bytes(b"two".to_vec()));
    cache.try_commit().unwrap();
    assert_eq!(
        store.try_get(&second).unwrap().value_bytes().as_ref(),
        b"two"
    );
    assert!(profiler.0.lock().is_empty());
    store.try_flush_durable().unwrap();
    assert_eq!(
        store.try_get(&first).unwrap().value_bytes().as_ref(),
        b"one"
    );
    assert_eq!(
        store.try_get(&second).unwrap().value_bytes().as_ref(),
        b"two"
    );
}

#[test]
fn pending_writes_commit_in_ascending_key_order_without_losing_operations() {
    let mut pending: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();
    pending.insert(b"c".to_vec(), None);
    pending.insert(b"a".to_vec(), Some(b"one".to_vec()));
    pending.insert(b"b".to_vec(), Some(b"two".to_vec()));
    pending.insert(b"\xffz".to_vec(), None);

    let ordered = snapshot::ordered_pending_writes(&pending);
    let keys: Vec<&[u8]> = ordered.iter().map(|(key, _)| key.as_slice()).collect();
    assert_eq!(keys, [b"a".as_slice(), b"b", b"c", b"\xffz"]);
    assert_eq!(
        ordered
            .iter()
            .map(|(_, value)| value.as_deref())
            .collect::<Vec<_>>(),
        [Some(b"one".as_slice()), Some(b"two".as_slice()), None, None]
    );

    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("ordered-commit"),
        ..StorageConfig::default()
    };
    let store = RocksDbStore::open(
        &config,
        WriteBatchConfig::default(),
        &Some(ReadCacheConfig::default()),
        false,
        false,
    )
    .unwrap();
    let mut snapshot = store.snapshot();
    {
        let snapshot = Arc::get_mut(&mut snapshot).unwrap();
        snapshot.put(b"b".to_vec(), b"seed".to_vec()).unwrap();
        snapshot.put(b"c".to_vec(), b"gone".to_vec()).unwrap();
        snapshot.try_commit().unwrap();
    }
    let mut snapshot = store.snapshot();
    {
        let snapshot = Arc::get_mut(&mut snapshot).unwrap();
        snapshot.delete(b"c".to_vec()).unwrap();
        snapshot.put(b"a".to_vec(), b"one".to_vec()).unwrap();
        snapshot.put(b"b".to_vec(), b"two".to_vec()).unwrap();
        snapshot.try_commit().unwrap();
    }
    assert_eq!(store.try_get(&b"a".to_vec()).unwrap(), b"one");
    assert_eq!(store.try_get(&b"b".to_vec()).unwrap(), b"two");
    assert!(store.try_get(&b"c".to_vec()).is_none());
}
