use super::*;
use crate::persistence::StoreCache;
use crate::persistence::providers::memory_store_provider::MemoryStoreProvider;
use crate::persistence::read_only_store::ReadOnlyStoreGeneric;
use crate::persistence::seek_direction::SeekDirection;
use crate::persistence::storage::StorageConfig;
use crate::persistence::store::Store;
use crate::persistence::store_provider::StoreProvider;
use crate::persistence::store_snapshot::StoreSnapshot;
use crate::persistence::write_batch_buffer::WriteBatchConfig;
use crate::persistence::write_store::WriteStore;
use crate::types::{StorageItem, StorageKey};
use std::fs;
use std::sync::Arc;
use tempfile::TempDir;

#[test]
fn opens_store_and_creates_directory() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb");
    let cfg = StorageConfig {
        path: db_path.clone(),
        ..Default::default()
    };

    let provider = RocksDBStoreProvider::new(cfg);
    let store = provider
        .get_store(db_path.to_str().unwrap())
        .expect("rocksdb store");
    assert!(db_path.exists(), "db path should be created");

    // basic snapshot call to ensure the store is usable
    let _snapshot = store.snapshot();
}

#[test]
fn durable_snapshot_commit_survives_reopen_with_high_throughput_profile() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb-durable-consensus");
    let key = vec![0xF4];
    let value = vec![0xA5; 128];

    {
        let provider = RocksDBStoreProvider::new(StorageConfig {
            path: db_path.clone(),
            ..Default::default()
        })
        .with_batch_config(WriteBatchConfig::high_throughput());
        let store = provider.get_store("").expect("rocksdb store");
        assert!(store.supports_durable_writes());

        let mut snapshot = store.snapshot();
        let snapshot = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
        snapshot
            .put_sync(key.clone(), value.clone())
            .expect("stage state");
        snapshot.try_commit_durable().expect("durable commit");
        assert_eq!(store.snapshot().try_get(&key), Some(value.clone()));
    }

    let reopened = RocksDBStoreProvider::new(StorageConfig {
        path: db_path,
        ..Default::default()
    })
    .with_batch_config(WriteBatchConfig::high_throughput())
    .get_store("")
    .expect("reopen rocksdb store");
    assert_eq!(reopened.snapshot().try_get(&key), Some(value));
}

#[test]
fn durable_flush_persists_wal_disabled_writes_across_reopen() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb-wal-disabled-durable");
    let key = vec![0xF5];
    let value = vec![0x3C; 96];

    {
        let provider = RocksDBStoreProvider::new(StorageConfig {
            path: db_path.clone(),
            ..Default::default()
        })
        .with_batch_config(WriteBatchConfig::high_throughput());
        let store = provider.get_store("").expect("rocksdb store");

        // A non-durable commit with the WAL disabled leaves the only copy in the
        // memtable, so a WAL sync alone would not survive a restart.
        let mut snapshot = store.snapshot();
        let snapshot = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
        snapshot
            .put_sync(key.clone(), value.clone())
            .expect("stage state");
        snapshot.try_commit().expect("commit without WAL record");
        store.try_flush_durable().expect("durable flush");
    }

    let reopened = RocksDBStoreProvider::new(StorageConfig {
        path: db_path,
        ..Default::default()
    })
    .with_batch_config(WriteBatchConfig::high_throughput())
    .get_store("")
    .expect("reopen rocksdb store");
    assert_eq!(
        reopened.snapshot().try_get(&key),
        Some(value),
        "a WAL-disabled write reported as durable must survive a restart"
    );
}

#[test]
fn catch_up_mode_keeps_the_wal_that_fast_sync_mode_drops() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb-catch-up");
    let wal_bytes = || {
        fs::read_dir(&db_path)
            .expect("db directory")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
            .map(|entry| {
                // `DirEntry::metadata()` reads directory-entry metadata (`FindNextFileW` on
                // Windows), which NTFS can lag behind open un-flushed WAL handles under heavy
                // parallel workspace test I/O; query the open file handle first, then `stat`.
                let path = entry.path();
                fs::File::open(&path)
                    .and_then(|file| file.metadata())
                    .or_else(|_| fs::metadata(&path))
                    .or_else(|_| entry.metadata())
                    .map(|meta| meta.len())
                    .unwrap_or(0)
            })
            .sum::<u64>()
    };
    let commit_row = |store: &RocksDbStore, key: u8| {
        let mut snapshot = store.snapshot();
        let snapshot = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
        snapshot.put_sync(vec![key], vec![0x21]).expect("stage row");
        snapshot.try_commit().expect("commit row");
    };

    let store = RocksDBStoreProvider::new(StorageConfig {
        path: db_path.clone(),
        ..Default::default()
    })
    .get_rocksdb_store("")
    .expect("rocksdb store");

    // Fast sync mode is the bulk-import setting: nothing reaches the WAL.
    store.enable_fast_sync_mode();
    commit_row(&store, 0xC6);
    assert_eq!(wal_bytes(), 0, "fast sync mode writes no WAL record");

    // Catch-up mode batches the same way but keeps the WAL on, unsynced.
    store.enable_catch_up_mode();
    {
        let config = *store.batch_config.read();
        assert!(!config.disable_wal, "catch-up mode keeps the WAL on");
        assert!(!config.sync_on_flush, "catch-up mode does not fsync");
    }
    commit_row(&store, 0xC7);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while wal_bytes() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        wal_bytes() > 0,
        "a catch-up commit must reach the WAL without a flush"
    );

    store.disable_catch_up_mode();
    assert_eq!(
        *store.batch_config.read(),
        WriteBatchConfig::durable(),
        "catch-up mode ends in the configuration the store was opened with"
    );

    // A profile the operator chose survives a catch-up as well.
    let chosen = WriteBatchConfig::balanced();
    let store = RocksDBStoreProvider::new(StorageConfig {
        path: tmp.path().join("rocksdb-chosen-profile"),
        ..Default::default()
    })
    .with_batch_config(chosen)
    .get_rocksdb_store("")
    .expect("rocksdb store");
    store.enable_catch_up_mode();
    assert_ne!(*store.batch_config.read(), chosen);
    store.disable_catch_up_mode();
    assert_eq!(
        *store.batch_config.read(),
        chosen,
        "a catch-up must not replace the operator's batch profile"
    );
}

#[test]
fn returns_error_when_path_is_file() {
    let tmp = TempDir::new().expect("tempdir");
    let file_path = tmp.path().join("not-a-dir");
    fs::write(&file_path, b"content").expect("write file");

    let cfg = StorageConfig {
        path: file_path.clone(),
        ..Default::default()
    };
    let provider = RocksDBStoreProvider::new(cfg);

    let result = provider.get_store(file_path.to_str().unwrap());
    match result {
        Ok(_) => panic!("expected failure when path is a file"),
        Err(err) => {
            assert!(
                err.to_string()
                    .to_ascii_lowercase()
                    .contains("failed to open rocksdb store"),
                "unexpected error: {err}"
            );
        }
    }
}

#[test]
fn snapshot_commit_invalidates_read_cache_for_updated_keys() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb-cache");
    let cfg = StorageConfig {
        path: db_path.clone(),
        ..Default::default()
    };

    let provider = RocksDBStoreProvider::new(cfg);
    let store = provider
        .get_store(db_path.to_str().unwrap())
        .expect("rocksdb store");

    let key = StorageKey::new(1, vec![0x42]);
    let value1 = StorageItem::from_bytes(vec![0x01]);
    let value2 = StorageItem::from_bytes(vec![0x02]);

    let mut writer = StoreCache::new_from_store(store.clone(), false);
    writer.add(key.clone(), value1.clone());
    writer.commit();

    let reader = StoreCache::new_from_store(store.clone(), false);
    assert_eq!(
        reader
            .get(&key)
            .expect("value must exist after first write")
            .to_value(),
        value1.to_value()
    );

    let mut writer2 = StoreCache::new_from_store(store.clone(), false);
    writer2.update(key.clone(), value2.clone());
    writer2.commit();

    let reader2 = StoreCache::new_from_store(store, false);
    assert_eq!(
        reader2
            .get(&key)
            .expect("updated value must be visible")
            .to_value(),
        value2.to_value()
    );
}

#[test]
fn snapshot_reads_overlay_pending_writes_and_deletes() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb-snapshot-overlay");
    let cfg = StorageConfig {
        path: db_path.clone(),
        ..Default::default()
    };

    let provider = RocksDBStoreProvider::new(cfg);
    let store = provider
        .get_store(db_path.to_str().unwrap())
        .expect("rocksdb store");

    let existing_key = StorageKey::new(7, vec![0x01]).to_array();
    let added_key = StorageKey::new(7, vec![0x02]).to_array();

    let mut writer = StoreCache::new_from_store(store.clone(), false);
    writer.add(
        StorageKey::from_bytes(&existing_key),
        StorageItem::from_bytes(vec![0xAA]),
    );
    writer.commit();

    let mut snapshot = store.snapshot();
    let snapshot_mut = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
    snapshot_mut.delete(existing_key.clone()).unwrap();
    snapshot_mut.put(added_key.clone(), vec![0xBB]).unwrap();

    assert_eq!(snapshot.try_get(&existing_key), None);
    assert_eq!(snapshot.try_get(&added_key), Some(vec![0xBB]));

    let entries: Vec<_> = snapshot
        .find(
            Some(&StorageKey::new(7, vec![]).to_array()),
            SeekDirection::Forward,
        )
        .collect();
    assert_eq!(entries, vec![(added_key, vec![0xBB])]);
}

#[test]
fn backward_prefix_find_returns_expected_rows_in_store_and_snapshot_views() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb-backward-prefix");
    let cfg = StorageConfig {
        path: db_path.clone(),
        ..Default::default()
    };

    let provider = RocksDBStoreProvider::new(cfg);
    let store = provider
        .get_store(db_path.to_str().unwrap())
        .expect("rocksdb store");

    let key_a = StorageKey::new(-5, vec![0x1d, 0x00, 0x00, 0x00, 0x00]);
    let key_b = StorageKey::new(-5, vec![0x1d, 0x00, 0x00, 0x00, 0x05]);
    let key_other = StorageKey::new(-5, vec![0x1e, 0x00, 0x00, 0x00, 0x00]);

    let mut writer = StoreCache::new_from_store(store.clone(), false);
    writer.add(key_a.clone(), StorageItem::from_bytes(vec![0x01]));
    writer.add(key_b.clone(), StorageItem::from_bytes(vec![0x02]));
    writer.add(key_other, StorageItem::from_bytes(vec![0x03]));
    writer.commit();

    let prefix = StorageKey::create(-5, 0x1d);
    let expected = vec![key_b.to_array(), key_a.to_array()];

    let store_keys: Vec<Vec<u8>> = store
        .find(Some(&prefix), SeekDirection::Backward)
        .map(|(k, _)| k.to_array())
        .collect();
    assert_eq!(store_keys, expected);

    let snapshot_cache = StoreCache::new_from_snapshot(store.snapshot());
    let snapshot_keys: Vec<Vec<u8>> = snapshot_cache
        .data_cache()
        .find(Some(&prefix), SeekDirection::Backward)
        .map(|(k, _)| k.to_array())
        .collect();
    assert_eq!(snapshot_keys, expected);
}

#[test]
fn snapshots_of_one_store_share_their_store_token() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = StorageConfig {
        path: tmp.path().join("rocksdb-store-token"),
        ..Default::default()
    };
    let store = RocksDBStoreProvider::new(cfg.clone())
        .get_store("")
        .expect("rocksdb store");

    let first: Arc<dyn StoreSnapshot> = store.snapshot();
    let second = store.snapshot();
    assert_ne!(first.store_token(), 0);
    assert_eq!(first.store_token(), second.store_token());
    assert_eq!(
        StoreCache::new_from_snapshot(second)
            .data_cache()
            .store_token(),
        first.store_token()
    );

    let other = RocksDBStoreProvider::new(StorageConfig {
        path: tmp.path().join("rocksdb-store-token-other"),
        ..cfg
    })
    .get_store("")
    .expect("other rocksdb store");
    assert_ne!(
        store.snapshot().store_token(),
        other.snapshot().store_token()
    );
}

#[test]
fn backward_raw_prefix_find_uses_rocksdb_prefix_bounds() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = StorageConfig {
        path: tmp.path().join("rocksdb-raw-prefix-bounds"),
        ..Default::default()
    };

    let mut store = RocksDbStore::open(&cfg, WriteBatchConfig::balanced(), &None, true, true)
        .expect("rocksdb store");

    for (key, value) in [
        (b"a\x00".to_vec(), vec![0x01]),
        (b"a\xff".to_vec(), vec![0x02]),
        (b"b".to_vec(), vec![0x03]),
    ] {
        store.put(key, value).expect("put raw row");
    }

    let prefix = b"a".to_vec();
    let expected = vec![b"a\xff".to_vec(), b"a\x00".to_vec()];

    let store_keys: Vec<_> = store
        .find(Some(&prefix), SeekDirection::Backward)
        .map(|(key, _)| key)
        .collect();
    assert_eq!(store_keys, expected);

    let snapshot = store.snapshot();
    let snapshot_keys: Vec<_> = snapshot
        .find(Some(&prefix), SeekDirection::Backward)
        .map(|(key, _)| key)
        .collect();
    assert_eq!(snapshot_keys, expected);
}

#[test]
fn forward_prefix_find_stops_at_prefix_boundary_in_all_views() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = StorageConfig {
        path: tmp.path().join("rocksdb-forward-prefix-bounds"),
        ..Default::default()
    };
    let provider = RocksDBStoreProvider::new(cfg);
    let store = provider.get_store("").expect("rocksdb store");

    let key_a = StorageKey::new(-5, vec![0x1d, 0x00]);
    let key_b = StorageKey::new(-5, vec![0x1d, 0xff]);
    let key_after = StorageKey::new(-5, vec![0x1e, 0x00]);
    let mut writer = StoreCache::new_from_store(Arc::clone(&store), false);
    for (key, value) in [(&key_a, 0x01), (&key_b, 0x02), (&key_after, 0x03)] {
        writer.add(key.clone(), StorageItem::from_bytes(vec![value]));
    }
    writer.commit();

    let prefix = StorageKey::create(-5, 0x1d);
    let expected = vec![key_a.to_array(), key_b.to_array()];
    let store_keys: Vec<_> = store
        .find(Some(&prefix), SeekDirection::Forward)
        .map(|(key, _)| key.to_array())
        .collect();
    assert_eq!(store_keys, expected);

    let snapshot = store.snapshot();
    let raw_prefix = prefix.to_array();
    let snapshot_keys: Vec<_> = snapshot
        .find(Some(&raw_prefix), SeekDirection::Forward)
        .map(|(key, _)| key)
        .collect();
    assert_eq!(snapshot_keys, expected);

    let snapshot_cache = StoreCache::new_from_snapshot(store.snapshot());
    let cache_keys: Vec<_> = snapshot_cache
        .data_cache()
        .find(Some(&prefix), SeekDirection::Forward)
        .map(|(key, _)| key.to_array())
        .collect();
    assert_eq!(cache_keys, expected);
}

#[test]
fn forward_raw_prefix_find_stops_at_prefix_boundary_in_store_and_snapshot() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = StorageConfig {
        path: tmp.path().join("rocksdb-forward-raw-prefix-bounds"),
        ..Default::default()
    };
    let mut store = RocksDbStore::open(&cfg, WriteBatchConfig::balanced(), &None, true, true)
        .expect("rocksdb store");
    for (key, value) in [
        (b"a\x00".to_vec(), vec![0x01]),
        (b"a\xff".to_vec(), vec![0x02]),
        (b"b".to_vec(), vec![0x03]),
    ] {
        store.put(key, value).expect("put raw row");
    }

    let prefix = b"a".to_vec();
    let expected = vec![b"a\x00".to_vec(), b"a\xff".to_vec()];
    let store_keys: Vec<_> = store
        .find(Some(&prefix), SeekDirection::Forward)
        .map(|(key, _)| key)
        .collect();
    assert_eq!(store_keys, expected);

    let snapshot = store.snapshot();
    let snapshot_keys: Vec<_> = snapshot
        .find(Some(&prefix), SeekDirection::Forward)
        .map(|(key, _)| key)
        .collect();
    assert_eq!(snapshot_keys, expected);
}

/// Commits one value to `store` and returns the key it was written under.
fn commit_row(store: &Arc<dyn Store>, key: u8) -> Vec<u8> {
    let key = vec![key];
    let mut snapshot = store.snapshot();
    let snapshot = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
    snapshot
        .put_sync(key.clone(), vec![0x11])
        .expect("stage row");
    snapshot.try_commit().expect("commit row");
    key
}

fn open_copy(path: std::path::PathBuf) -> Arc<dyn Store> {
    RocksDBStoreProvider::new(StorageConfig {
        path,
        ..Default::default()
    })
    .get_store("")
    .expect("open checkpoint copy")
}

#[test]
fn checkpoint_is_a_point_in_time_copy_of_a_live_store() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb-checkpoint");
    let copy_path = tmp.path().join("copy");
    let provider = RocksDBStoreProvider::new(StorageConfig {
        path: db_path,
        ..Default::default()
    })
    .with_batch_config(WriteBatchConfig::high_throughput());
    let store = provider.get_store("").expect("rocksdb store");

    // One row lives only in the memtable: the WAL is disabled and nothing has
    // flushed it, so a copy that skipped the memtable would lose it.
    let memtable_key = commit_row(&store, 0xA1);
    store.checkpoint(&copy_path).expect("checkpoint live store");
    let after_key = commit_row(&store, 0xB2);

    assert!(
        copy_path.join("CURRENT").exists(),
        "copy is a RocksDB directory"
    );
    let restored = open_copy(copy_path);
    assert_eq!(restored.snapshot().try_get(&memtable_key), Some(vec![0x11]));
    assert_eq!(
        restored.snapshot().try_get(&after_key),
        None,
        "a write after the checkpoint must not be in the copy"
    );
    assert_eq!(store.snapshot().try_get(&after_key), Some(vec![0x11]));
}

#[test]
fn checkpoint_refuses_an_existing_directory() {
    let tmp = TempDir::new().expect("tempdir");
    let provider = RocksDBStoreProvider::new(StorageConfig {
        path: tmp.path().join("rocksdb-checkpoint-exists"),
        ..Default::default()
    });
    let store = provider.get_store("").expect("rocksdb store");
    let copy_path = tmp.path().join("copy");
    store.checkpoint(&copy_path).expect("first checkpoint");

    // An existing directory may be a backup that is still needed, so the copy
    // must fail instead of merging two points in time into it.
    assert!(store.checkpoint(&copy_path).is_err());
}

#[test]
fn checkpoint_all_copies_every_live_store_in_opening_order() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path().join("live");
    let provider = RocksDBStoreProvider::new(StorageConfig {
        path: base.join("Data"),
        ..Default::default()
    });
    let main = provider.get_store("").expect("main store");
    let logs = provider
        .get_store(base.join("ApplicationLogs").to_str().unwrap())
        .expect("log store");
    let main_key = commit_row(&main, 0x01);
    let logs_key = commit_row(&logs, 0x02);

    let target = tmp.path().join("backup");
    let checkpoints = provider
        .checkpoint_all(&target)
        .expect("checkpoint all stores");
    let names: Vec<&str> = checkpoints
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, vec!["Data", "ApplicationLogs"]);
    assert_eq!(
        checkpoints[0].checkpoint_path,
        target.join("Data"),
        "each store lands in the directory its name gives"
    );
    assert_eq!(checkpoints[1].source_path, base.join("ApplicationLogs"));
    assert_eq!(
        open_copy(target.join("Data")).snapshot().try_get(&main_key),
        Some(vec![0x11])
    );
    assert_eq!(
        open_copy(target.join("ApplicationLogs"))
            .snapshot()
            .try_get(&logs_key),
        Some(vec![0x11])
    );

    // A store the node closed is skipped, and a name that is taken twice is
    // still told apart by its suffix.
    drop(logs);
    let second_named = provider
        .get_store(base.join("other").join("Data").to_str().unwrap())
        .expect("second store named Data");
    let second = provider
        .checkpoint_all(&tmp.path().join("backup-2"))
        .expect("second checkpoint");
    let names: Vec<&str> = second.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["Data", "Data-2"]);
    drop(second_named);
}

#[test]
fn checkpoint_all_without_a_live_store_fails() {
    let tmp = TempDir::new().expect("tempdir");
    let provider = RocksDBStoreProvider::new(StorageConfig {
        path: tmp.path().join("rocksdb-no-live-store"),
        ..Default::default()
    });
    let err = provider
        .checkpoint_all(&tmp.path().join("backup"))
        .expect_err("no store to copy");
    assert!(
        err.to_string().contains("no open store"),
        "unexpected error: {err}"
    );
    assert!(
        !tmp.path().join("backup").exists(),
        "a refused checkpoint must not leave a directory behind"
    );
}

#[test]
fn checkpoint_all_refuses_a_target_that_overlaps_an_open_store() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path().join("live");
    let provider = RocksDBStoreProvider::new(StorageConfig {
        path: base.join("Data"),
        ..Default::default()
    });
    let store = provider.get_store("").expect("main store");

    // A target inside the open store is refused before anything is created.
    // (A target that holds the store cannot be new, so it is refused as an
    // existing directory first.)
    let inside = base.join("Data").join("backup");
    let err = provider
        .checkpoint_all(&inside)
        .expect_err("target inside the store");
    assert!(
        err.to_string().contains("overlaps the open store"),
        "unexpected error: {err}"
    );
    assert!(!inside.exists(), "{} was not created", inside.display());

    // A sibling of the stores is the normal layout and still works.
    provider
        .checkpoint_all(&tmp.path().join("backups").join("nightly"))
        .expect("sibling target");
    drop(store);
}

#[test]
fn memory_provider_refuses_checkpoints() {
    let tmp = TempDir::new().expect("tempdir");
    let err = MemoryStoreProvider::new()
        .checkpoint_all(&tmp.path().join("backup"))
        .expect_err("memory has nothing to copy");
    assert!(
        err.to_string().contains("Memory"),
        "unexpected error: {err}"
    );
}

#[test]
fn key_space_sizes_group_entries_by_leading_key_bytes() {
    let tmp = TempDir::new().expect("tempdir");
    let path = tmp.path().join("rocksdb-key-space");
    let provider = RocksDBStoreProvider::new(StorageConfig {
        path: path.clone(),
        ..Default::default()
    });
    let store = provider.get_store("").expect("rocksdb store");

    // Two blocks (ledger id -4, prefix 0x05), one transaction, and a key that is
    // shorter than the grouping length.
    let ledger = [0xFCu8, 0xFF, 0xFF, 0xFF];
    let key = |tail: &[u8]| [ledger.as_slice(), tail].concat();
    for (key, value_len) in [
        (key(&[0x05, 1]), 10),
        (key(&[0x05, 2]), 20),
        (key(&[0x0B, 1]), 40),
        (vec![0x01, 0x02], 5),
    ] {
        let mut snapshot = store.snapshot();
        let snapshot = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
        snapshot
            .put_sync(key, vec![0xAA; value_len])
            .expect("stage row");
        snapshot.try_commit().expect("commit row");
    }

    let group = |prefix: Vec<u8>, entries: u64, bytes: u64| crate::persistence::StoreKeySpace {
        prefix,
        entries,
        bytes,
    };
    let expected = crate::persistence::StoreKeySpaceReport {
        entries: 4,
        bytes: 95,
        groups: vec![
            // Largest first; every key is six bytes long except the short one.
            group(key(&[0x0B]), 1, 46),
            group(key(&[0x05]), 2, 42),
            group(vec![0x01, 0x02], 1, 7),
        ],
    };
    assert_eq!(
        store.key_space_sizes(5).expect("store sizes"),
        expected,
        "the store groups by five leading key bytes"
    );

    let stores = provider.key_space_sizes(5).expect("provider sizes");
    assert_eq!(stores.len(), 1, "one store is open");
    assert_eq!(
        std::path::absolute(&path).expect("absolute path"),
        stores[0].source_path
    );
    assert_eq!(stores[0].report, expected);

    // Two leading bytes merge both ledger prefixes into one group.
    let merged = store.key_space_sizes(2).expect("store sizes");
    assert_eq!(
        merged.groups.iter().map(|g| g.entries).collect::<Vec<_>>(),
        vec![3, 1]
    );

    drop(store);
    let err = provider
        .key_space_sizes(5)
        .expect_err("no store to measure");
    assert!(
        err.to_string().contains("no open store"),
        "unexpected error: {err}"
    );
}

#[test]
fn stores_without_a_key_space_report_refuse_to_measure() {
    let err = MemoryStoreProvider::new()
        .key_space_sizes(5)
        .expect_err("memory provider does not measure");
    assert!(
        err.to_string().contains("does not report store sizes"),
        "unexpected error: {err}"
    );

    let store = MemoryStoreProvider::new()
        .get_store("")
        .expect("memory store");
    assert!(store.key_space_sizes(5).is_err());
}

#[test]
fn commit_tracked_and_raw_entries_invalidates_read_cache_when_entries_empty() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("rocksdb-raw-invalidation");
    let provider = RocksDBStoreProvider::new(StorageConfig {
        path: db_path.clone(),
        ..Default::default()
    });
    let store = provider
        .get_store(db_path.to_str().expect("utf8 path"))
        .expect("rocksdb store");

    let key = StorageKey::new(i32::MIN, b"mpt-root".to_vec());
    let key_bytes = key.to_array();

    // Populate the store and warm the store's internal read cache with `old`.
    {
        let mut snapshot = store.snapshot();
        let snapshot_mut = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
        snapshot_mut
            .put(key_bytes.clone(), b"old".to_vec())
            .expect("seed");
        snapshot_mut.commit();
    }
    assert_eq!(
        store.try_get(&key).map(|item| item.to_value()),
        Some(b"old".to_vec())
    );

    // Commit only `raw_puts` (no tracked `entries`) directly through the store.
    store
        .commit_tracked_and_raw_entries(&mut [], &[(key_bytes, b"new".to_vec())], None)
        .expect("raw commit supported")
        .expect("raw commit");

    assert_eq!(
        store.try_get(&key).map(|item| item.to_value()),
        Some(b"new".to_vec())
    );
}
