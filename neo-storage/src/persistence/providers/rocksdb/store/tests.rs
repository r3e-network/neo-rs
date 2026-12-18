use super::*;
use std::collections::HashMap;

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

#[test]
fn cloned_rocksdb_store_shares_batch_config_and_wal_gen_counters() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("shared-batch-config"),
        ..StorageConfig::default()
    };
    let store =
        RocksDbStore::open(&config, WriteBatchConfig::durable(), &None, false, false).unwrap();
    let cloned = store.clone();

    store.enable_fast_sync_mode();
    assert!(cloned.batch_config.read().disable_wal);

    store.disable_fast_sync_mode();
    assert!(!cloned.batch_config.read().disable_wal);
}

#[test]
fn rocksdb_find_backward_from_bounds_scan_on_store_and_snapshots() {
    use crate::persistence::{ReadOnlyStoreGeneric, Store, WriteStore};

    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("bounded-reverse"),
        ..StorageConfig::default()
    };
    let mut store =
        RocksDbStore::open(&config, WriteBatchConfig::default(), &None, false, false).unwrap();
    for i in 0u16..500 {
        let mut key = vec![0x01];
        key.extend_from_slice(&i.to_be_bytes());
        store.put(key, i.to_be_bytes().to_vec()).unwrap();
    }
    let upper = [0x01u8, 0x00, 0x27].to_vec(); // index 39
    let prefix = vec![0x01u8];

    let store_rows: Vec<u16> = store
        .find_backward_from(Some(&prefix), &upper)
        .take(5)
        .map(|(k, _)| u16::from_be_bytes([k[1], k[2]]))
        .collect();
    assert_eq!(store_rows, vec![39, 38, 37, 36, 35]);

    // Clean snapshot bounded seek
    let clean_snap = store.snapshot();
    let clean_rows: Vec<u16> = clean_snap
        .find_backward_from(Some(&prefix), &upper)
        .take(5)
        .map(|(k, _)| u16::from_be_bytes([k[1], k[2]]))
        .collect();
    assert_eq!(clean_rows, vec![39, 38, 37, 36, 35]);

    // Dirty snapshot with an uncommitted delete of 38 and insert of 39's suffix
    let mut dirty_snap = store.snapshot();
    {
        let dirty = Arc::get_mut(&mut dirty_snap).unwrap();
        dirty.delete(vec![0x01, 0x00, 38]).unwrap();
        dirty.put(vec![0x01, 0x00, 39, 0x01], vec![9]).unwrap();
    }
    let dirty_rows: Vec<Vec<u8>> = dirty_snap
        .find_backward_from(Some(&prefix), &upper)
        .take(4)
        .map(|(k, _)| k)
        .collect();
    assert_eq!(
        dirty_rows,
        vec![
            vec![0x01, 0x00, 39, 0x01],
            vec![0x01, 0x00, 39],
            vec![0x01, 0x00, 37],
            vec![0x01, 0x00, 36],
        ]
    );

    // Inverted bounds (upper_bound_prefix < key_prefix) must return empty cleanly.
    assert_eq!(
        store
            .find_backward_from(Some(&vec![0x05]), &vec![0x01])
            .count(),
        0
    );
    assert_eq!(
        clean_snap
            .find_backward_from(Some(&vec![0x05]), &vec![0x01])
            .count(),
        0
    );
    assert_eq!(
        dirty_snap
            .find_backward_from(Some(&vec![0x05]), &vec![0x01])
            .count(),
        0
    );
}

#[test]
fn seek_limited_without_prefix_uses_serialized_byte_order_across_signed_ids() {
    use crate::StorageKey;
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{ReadOnlyStore, SeekDirection};

    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("seek-signed-ids"),
        ..StorageConfig::default()
    };
    let mut rocks =
        RocksDbStore::open(&config, WriteBatchConfig::default(), &None, false, false).unwrap();
    let mut mem = MemoryStore::new();

    let entries = [
        (StorageKey::new(10, b"pos10".to_vec()), b"v10".to_vec()),
        (StorageKey::new(20, b"pos20".to_vec()), b"v20".to_vec()),
        (StorageKey::new(-5, b"neg5".to_vec()), b"vn5".to_vec()),
        (StorageKey::new(-1, b"neg1".to_vec()), b"vn1".to_vec()),
    ];
    for (k, v) in &entries {
        rocks.put(k.to_array(), v.clone()).unwrap();
        mem.put(k.to_array(), v.clone()).unwrap();
    }

    // Forward without prefix from positive contract id 10 must include negative native IDs (-5, -1)
    // whose serialized LE bytes start with 0xFB / 0xFF (after 0x0A).
    let start_pos = StorageKey::new(10, b"pos10".to_vec());
    assert_eq!(
        rocks.seek_limited(None, Some(&start_pos), SeekDirection::Forward, 10),
        mem.seek_limited(None, Some(&start_pos), SeekDirection::Forward, 10)
    );

    // Backward without prefix from negative contract id -1 must include positive IDs (20, 10).
    let start_neg = StorageKey::new(-1, b"neg1".to_vec());
    assert_eq!(
        rocks.seek_limited(None, Some(&start_neg), SeekDirection::Backward, 10),
        mem.seek_limited(None, Some(&start_neg), SeekDirection::Backward, 10)
    );
}

#[test]
fn seek_limited_with_prefix_intersects_out_of_prefix_cursors_across_backends_and_snapshots() {
    use crate::StorageKey;
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{ReadOnlyStore, SeekDirection, StoreCache};

    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("seek-prefix-cursor"),
        ..StorageConfig::default()
    };
    let mut rocks =
        RocksDbStore::open(&config, WriteBatchConfig::default(), &None, false, false).unwrap();
    let mut mem = MemoryStore::new();

    for (k, v) in [
        (StorageKey::new(4, b"a".to_vec()), b"v4".to_vec()),
        (StorageKey::new(5, b"a".to_vec()), b"v5a".to_vec()),
        (StorageKey::new(5, b"b".to_vec()), b"v5b".to_vec()),
        (StorageKey::new(6, b"a".to_vec()), b"v6".to_vec()),
        (StorageKey::new(-1, b"neg".to_vec()), b"vn1".to_vec()),
    ] {
        rocks.put(k.to_array(), v.clone()).unwrap();
        mem.put(k.to_array(), v).unwrap();
    }

    let rocks_snap = StoreCache::new(Arc::new(rocks.clone()));
    let mem_snap = StoreCache::new(Arc::new(mem.clone()));
    let prefix5 = StorageKey::new(5, Vec::new());
    let before = StorageKey::new(4, b"z".to_vec());
    let after_pos = StorageKey::new(6, b"a".to_vec());
    let after_neg = StorageKey::new(-1, b"neg".to_vec());

    // Forward with cursor past prefix (positive OR negative serialized-after id) must be empty.
    for cursor in [&after_pos, &after_neg] {
        assert!(
            rocks
                .seek_limited(Some(&prefix5), Some(cursor), SeekDirection::Forward, 10)
                .is_empty()
        );
        assert!(
            mem.seek_limited(Some(&prefix5), Some(cursor), SeekDirection::Forward, 10)
                .is_empty()
        );
        assert!(
            rocks_snap
                .seek_limited(Some(&prefix5), Some(cursor), SeekDirection::Forward, 10)
                .is_empty()
        );
        assert!(
            mem_snap
                .seek_limited(Some(&prefix5), Some(cursor), SeekDirection::Forward, 10)
                .is_empty()
        );
    }

    // Backward with cursor before prefix must be empty.
    assert!(
        rocks
            .seek_limited(Some(&prefix5), Some(&before), SeekDirection::Backward, 10)
            .is_empty()
    );
    assert!(
        mem.seek_limited(Some(&prefix5), Some(&before), SeekDirection::Backward, 10)
            .is_empty()
    );
    assert!(
        rocks_snap
            .seek_limited(Some(&prefix5), Some(&before), SeekDirection::Backward, 10)
            .is_empty()
    );
    assert!(
        mem_snap
            .seek_limited(Some(&prefix5), Some(&before), SeekDirection::Backward, 10)
            .is_empty()
    );

    // Forward from before-prefix cursor returns full prefix 5 range.
    let expected_fwd = vec![
        (
            StorageKey::new(5, b"a".to_vec()),
            StorageItem::from_bytes(b"v5a".to_vec()),
        ),
        (
            StorageKey::new(5, b"b".to_vec()),
            StorageItem::from_bytes(b"v5b".to_vec()),
        ),
    ];
    assert_eq!(
        rocks.seek_limited(Some(&prefix5), Some(&before), SeekDirection::Forward, 10),
        expected_fwd
    );
    assert_eq!(
        mem.seek_limited(Some(&prefix5), Some(&before), SeekDirection::Forward, 10),
        expected_fwd
    );

    // Backward from past-prefix cursor returns reverse prefix 5 range.
    let expected_bwd = vec![expected_fwd[1].clone(), expected_fwd[0].clone()];
    for cursor in [&after_pos, &after_neg] {
        assert_eq!(
            rocks.seek_limited(Some(&prefix5), Some(cursor), SeekDirection::Backward, 10),
            expected_bwd
        );
        assert_eq!(
            mem.seek_limited(Some(&prefix5), Some(cursor), SeekDirection::Backward, 10),
            expected_bwd
        );
    }

    // StoreCache::seek_limited without prefix respects serialized byte order for signed IDs.
    let start_pos = StorageKey::new(5, b"b".to_vec());
    assert_eq!(
        rocks_snap.seek_limited(None, Some(&start_pos), SeekDirection::Forward, 10),
        mem_snap.seek_limited(None, Some(&start_pos), SeekDirection::Forward, 10)
    );
}

#[test]
fn stage_commit_only_raw_writes_commits_to_rocksdb() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("commit-only-raw"),
        ..StorageConfig::default()
    };
    let store: Arc<dyn Store> = Arc::new(
        RocksDbStore::open(&config, WriteBatchConfig::default(), &None, false, false).unwrap(),
    );

    let key = StorageKey::new(-4, vec![0x09, 0, 0, 0, 1]);
    let tx = crate::persistence::StoreTransaction::from_store(Arc::clone(&store), false);
    tx.cache()
        .data_cache()
        .stage_commit_only_raw_writes(vec![(key.to_array(), b"raw-hash".to_vec())])
        .unwrap();
    tx.commit().unwrap();

    assert_eq!(store.try_get(&key).unwrap().to_value(), b"raw-hash");
}

#[test]
fn wire_encoded_write_batch_matches_rocksdb_write_batch_bit_for_bit() {
    let k1 = StorageKey::new(-4, vec![0x01, 0x02]);
    let k2 = StorageKey::new(7, vec![0xAA; 200]); // triggers multi-byte varint32 (> 127)
    let k3 = StorageKey::new(7, b"del-me".to_vec());
    let v1 = b"small-val".as_slice();
    let v2_owned = vec![0x5Bu8; 16_500]; // triggers 3-byte varint32 (> 16383)
    let entries = vec![
        (&k1, Some(v1)),
        (&k2, Some(v2_owned.as_slice())),
        (&k3, None),
    ];

    let mut arena = crate::persistence::data_cache::RawWriteArena::new();
    arena.push(b"\x00\x00\x00\x80\xf0node1", b"mpt-payload-1");
    arena.push(b"\x00\x00\x00\x80\xf0node2", b""); // empty value edge case

    let owned = vec![(b"owned-k".to_vec(), b"owned-v".to_vec())];
    let singletons = vec![(b"\x00\x00\x00\x80\x05".to_vec(), b"root-idx".to_vec())];

    let wire_batch =
        build_write_batch_from_tracked_and_raw(&entries, Some(&arena), &owned, &singletons);

    let mut ref_batch = WriteBatch::default();
    for (k, v) in &entries {
        k.with_serialized_bytes(|raw| match v {
            Some(val) => ref_batch.put(raw, val),
            None => ref_batch.delete(raw),
        });
    }
    for (k, v) in arena.iter() {
        ref_batch.put(k, v);
    }
    for (k, v) in owned.iter().chain(singletons.iter()) {
        ref_batch.put(k, v);
    }

    assert_eq!(wire_batch.len(), ref_batch.len());
    assert_eq!(wire_batch.data(), ref_batch.data());

    // Round-trip through a real RocksDB instance including deletes and multi-byte varints.
    let temp = tempfile::TempDir::new().unwrap();
    let config = StorageConfig {
        path: temp.path().join("wire-batch"),
        ..StorageConfig::default()
    };
    let store =
        RocksDbStore::open(&config, WriteBatchConfig::default(), &None, false, false).unwrap();
    assert!(store.supports_direct_commit());
    store.put_raw(k3.to_array(), b"prior".to_vec()).unwrap();
    let mut entries_mut = entries;
    store
        .commit_tracked_and_raw_arena_impl(
            &mut entries_mut,
            Some(&arena),
            &owned,
            &singletons,
            None,
        )
        .unwrap();
    assert_eq!(store.try_get(&k1).unwrap().to_value(), v1);
    assert_eq!(store.try_get(&k2).unwrap().to_value(), v2_owned);
    assert!(store.try_get(&k3).is_none());
    assert_eq!(
        store
            .try_get(&StorageKey::from_bytes(b"\x00\x00\x00\x80\xf0node1"))
            .unwrap()
            .to_value(),
        b"mpt-payload-1"
    );
    assert_eq!(
        store
            .try_get(&StorageKey::from_bytes(b"\x00\x00\x00\x80\xf0node2"))
            .unwrap()
            .to_value(),
        b""
    );
    assert_eq!(
        store
            .try_get(&StorageKey::from_bytes(b"\x00\x00\x00\x80\x05"))
            .unwrap()
            .to_value(),
        b"root-idx"
    );
}
