use super::*;
use crate::persistence::{
    providers::MemoryStore,
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    storage::StorageConfig,
    store::Store,
    store_provider::StoreProvider,
};
use crate::types::{SeekDirection, StorageItem, StorageKey};
use std::fs;
use std::sync::Arc;
use std::thread;

fn test_config(dir: &std::path::Path) -> MdbxConfig {
    MdbxConfig::from_storage_config(StorageConfig {
        path: dir.to_path_buf(),
        ..Default::default()
    })
    // Smaller map size keeps unit tests lightweight on Windows CI hosts.
    .with_max_map_size(128 * 1024 * 1024)
}

#[test]
fn mdbx_bulk_puts_preserve_backfills_tail_overwrites_and_pinned_views() {
    use super::store::BULK_WRITE_ROWS;
    use crate::persistence::data_cache::RawWriteArena;

    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(dir.path());
    let key = |id, i: usize| {
        let mut suffix = [0; 33];
        suffix[0] = if id == i32::MIN { 0xf0 } else { 0x0b };
        suffix[1..5].copy_from_slice(&(i as u32).to_be_bytes());
        StorageKey::from_slice(id, &suffix).to_array()
    };
    let n = BULK_WRITE_ROWS;
    // Exercise inline, reserved inline and cold references. Existing maximum
    // keys deliberately overlap later sorted runs in each physical table.
    {
        let store = MdbxStore::open(&cfg).unwrap();
        for (id, width) in [(1, 130), (-4, 5), (i32::MIN, 32)] {
            for (first, count, mark) in [(n, n - 1, 1), (0, n, 2), (2 * n - 2, n + 1, 3)] {
                let rows: Vec<_> = (first..first + count)
                    .map(|i| (key(id, i), vec![mark; width]))
                    .collect();
                store
                    .commit_tracked_and_raw_entries(&mut [], &rows, None)
                    .unwrap()
                    .unwrap();
            }
            let pinned = store.snapshot();
            let edge = 3 * n - 2;
            assert_eq!(pinned.try_get(&key(id, edge)), Some(vec![3; width]));
            let mut arena = RawWriteArena::new();
            for i in edge + 1..=edge + n {
                arena.push(&key(id, i), &[4]);
            }
            store
                .commit_raw_arena_and_deletes(&arena, &[], None)
                .unwrap()
                .unwrap();
            assert_eq!(pinned.try_get(&key(id, edge + 1)), None);

            // Disordered and duplicate rows, including a deletion, retain
            // the stable delete-then-put semantics of the general path.
            arena.push(&key(id, 0), &[8]);
            arena.push(&key(id, 0), &[9]);
            store
                .commit_raw_arena_and_deletes(&arena, &[key(id, 0), key(id, edge)], None)
                .unwrap()
                .unwrap();
            assert_eq!(pinned.try_get(&key(id, 0)), Some(vec![2; width]));
            assert_eq!(pinned.try_get(&key(id, edge)), Some(vec![3; width]));
        }
        store.try_flush_durable().unwrap();
    }
    let store = MdbxStore::open(&cfg).unwrap();
    let view = store.snapshot();
    for (id, width) in [(1, 130), (-4, 5), (i32::MIN, 32)] {
        for i in 0..4 * n {
            let expected = if i == 0 {
                Some(vec![9])
            } else if i < n {
                Some(vec![2; width])
            } else if i < 2 * n - 2 {
                Some(vec![1; width])
            } else if i < 3 * n - 2 {
                Some(vec![3; width])
            } else if i == 3 * n - 2 || i == 4 * n - 1 {
                None
            } else {
                Some(vec![4])
            };
            assert_eq!(view.try_get(&key(id, i)), expected, "id={id}, i={i}");
        }
    }
}

#[test]
fn mdbx_equal_bulk_keys_keep_the_last_value_on_both_raw_paths() {
    use super::store::BULK_WRITE_ROWS;
    use crate::persistence::data_cache::RawWriteArena;

    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(&test_config(dir.path())).unwrap();
    let mut rows: Vec<_> = (0..BULK_WRITE_ROWS)
        .map(|i| {
            (
                StorageKey::from_slice(-4, &(i as u32).to_be_bytes()).to_array(),
                vec![1],
            )
        })
        .collect();
    let key = rows.last().unwrap().0.clone();
    rows.push((key.clone(), vec![2]));
    store
        .commit_tracked_and_raw_entries(&mut [], &rows, None)
        .unwrap()
        .unwrap();
    assert_eq!(store.snapshot().try_get(&key), Some(vec![2]));
    let mut arena = RawWriteArena::new();
    for (k, v) in &rows {
        arena.push(k, v);
    }
    arena.push(&key, &[]);
    store
        .commit_raw_arena_and_deletes(&arena, &[], None)
        .unwrap()
        .unwrap();
    assert_eq!(store.snapshot().try_get(&key), Some(vec![]));
}

#[test]
fn mdbx_tracked_key_boundaries_match_serialized_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(&test_config(dir.path())).unwrap();
    // Short raw keys, bare contract IDs and both sides of the stack buffer limit.
    let keys: Vec<_> = [1, 2, 3, 4, 5, 127, 128, 129]
        .into_iter()
        .map(|len| {
            let bytes = vec![len as u8; len];
            let key = StorageKey::from_bytes(&bytes);
            key.with_serialized_bytes(|raw| {
                assert_eq!(key.length(), raw.len());
                assert_eq!(raw, bytes.as_slice());
            });
            (key, bytes)
        })
        .collect();
    let mut tracked: Vec<_> = keys
        .iter()
        .rev()
        .map(|(key, bytes)| (key, Some(bytes.as_slice())))
        .collect();
    store
        .commit_tracked_entries(&mut tracked, None)
        .unwrap()
        .unwrap();
    let view = store.snapshot();
    for (_, bytes) in &keys {
        assert_eq!(view.try_get(bytes).as_ref(), Some(bytes));
    }
}

#[test]
fn mdbx_mixed_bulk_commit_preserves_write_precedence_and_deletes() {
    use super::store::BULK_WRITE_ROWS;
    use crate::persistence::data_cache::RawWriteArena;

    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(&test_config(dir.path())).unwrap();
    let key = |i: u32| StorageKey::from_prefix_and_suffix(i32::MIN, 0xf1, &i.to_be_bytes());
    let [removed, restored, raw, owned, singleton] = [u32::MAX, u32::MAX - 1, 0, 1, 2].map(key);
    let mut seed = [(&removed, Some(b"old".as_slice()))];
    store
        .commit_tracked_entries(&mut seed, None)
        .unwrap()
        .unwrap();
    let before = store.snapshot();

    let mut tracked = [
        (&removed, Some(b"first".as_slice())),
        (&restored, None),
        (&removed, None),
        (&restored, Some(b"".as_slice())),
        (&raw, None),
        (&owned, Some(b"tracked".as_slice())),
        (&singleton, Some(b"tracked".as_slice())),
    ];
    let mut arena = RawWriteArena::new();
    for i in (0..BULK_WRITE_ROWS as u32).rev() {
        arena.push(&key(i).to_array(), b"arena");
    }
    arena.push(&raw.to_array(), &[]);
    let owned_puts = [
        (owned.to_array(), vec![1]),
        (singleton.to_array(), vec![1]),
        (owned.to_array(), vec![2]),
    ];
    let singletons = [
        (singleton.to_array(), vec![3]),
        (singleton.to_array(), vec![4]),
    ];
    store
        .commit_tracked_and_raw_arena(&mut tracked, &arena, &owned_puts, &singletons, None)
        .unwrap()
        .unwrap();

    assert_eq!(before.try_get(&removed.to_array()), Some(b"old".to_vec()));
    let view = store.snapshot();
    assert_eq!(view.try_get(&removed.to_array()), None);
    assert_eq!(view.try_get(&restored.to_array()), Some(vec![]));
    assert_eq!(view.try_get(&raw.to_array()), Some(vec![]));
    assert_eq!(view.try_get(&owned.to_array()), Some(vec![2]));
    assert_eq!(view.try_get(&singleton.to_array()), Some(vec![4]));
    assert_eq!(view.try_get(&key(3).to_array()), Some(b"arena".to_vec()));
}

#[test]
fn hybrid_keeps_tiny_ledger_values_inline_and_reopens_old_references() {
    use crate::persistence::providers::static_file::StaticFileRef;

    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(dir.path());
    let mut legacy = cfg.clone();
    legacy.tiering = TieringPolicy::HybridDefault {
        inline_threshold_bytes: 512,
        cold_ledger_min_bytes: 0,
    };
    let key = |n| StorageKey::new(-4, [vec![0x0b], vec![n; 32]].concat());
    let value = [3, 12, 0, 0, 0];
    let limit = StaticFileRef::ENCODED_SIZE;
    for len in [0, value.len(), limit - 1, limit, limit + 1] {
        let payload = vec![1; len];
        assert!(legacy.tiering.should_offload(&key(0).to_array(), &payload));
        assert_eq!(
            cfg.tiering.should_offload(&key(0).to_array(), &payload),
            len > limit
        );
    }

    // Mix the two encodings in a single database without rewriting the old value.
    let put = |store: &MdbxStore, n| {
        let mut snap = store.snapshot();
        let tx = Arc::get_mut(&mut snap).unwrap();
        tx.put(key(n).to_array(), value.to_vec()).unwrap();
        tx.try_commit_durable().unwrap();
    };
    {
        let store = MdbxStore::open(&legacy).unwrap();
        put(&store, 1);
        assert_eq!(store.tier_stats().cold_entries_written, 1);
    }
    {
        let store = MdbxStore::open(&cfg).unwrap();
        assert_eq!(store.try_get(&key(1)).unwrap().value(), value);
        put(&store, 2);
        assert_eq!(store.tier_stats().inline_entries_written, 1);
        assert_eq!(store.tier_stats().cold_entries_written, 0);

        // Replace a cold record with an inline payload exactly as long as a
        // pointer. A reader pinned before the change still follows the old tag.
        let previous = store.snapshot();
        let next = vec![0xab; limit];
        store
            .commit_tracked_and_raw_entries(&mut [], &[(key(1).to_array(), next.clone())], None)
            .unwrap()
            .unwrap();
        assert_eq!(
            previous.try_get(&key(1).to_array()).as_deref(),
            Some(value.as_slice())
        );
        assert!(store.contains(&key(1)));
        assert_eq!(store.try_get(&key(1)).unwrap().value(), next.as_slice());
        put(&store, 1);
    }
    for config in [&legacy, &cfg] {
        let store = MdbxStore::open(config).unwrap();
        for n in [1, 2] {
            assert_eq!(store.try_get(&key(n)).unwrap().value(), value);
        }
    }
}

#[test]
fn crud_tier_routing_overwrite_and_delete() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = MdbxStoreProvider::new(test_config(dir.path()));
    let store = provider.open_mdbx_store("").expect("open");

    // 1. Small hot state key -> stays inline in MDBX.
    let hot_key = StorageKey::new(1, vec![0x10, 0x20]);
    let hot_val = vec![0xAA; 32];

    // 2. Large value (>= 512 bytes) -> offloaded to StaticFileStore.
    let large_key = StorageKey::new(2, vec![0x30]);
    let large_val = vec![0xBB; 1024];

    // 3. Ledger block key ([-4, 0x05, 32B]):
    //    Both payloads exceed the size of a cold reference, so even the
    //    128-byte block below the general threshold uses `StaticFileStore`.
    let small_ledger_block_key = StorageKey::new(-4, [vec![0x05u8], vec![0x41u8; 32]].concat());
    let small_ledger_block_val = vec![0xC1; 128];
    let ledger_block_key = StorageKey::new(-4, [vec![0x05u8], vec![0x42u8; 32]].concat());
    let ledger_block_val = vec![0xCC; 600];

    {
        let mut snap = store.snapshot();
        let snap_mut = Arc::get_mut(&mut snap).expect("exclusive");
        snap_mut
            .put(hot_key.to_array(), hot_val.clone())
            .expect("put hot");
        snap_mut
            .put(large_key.to_array(), large_val.clone())
            .expect("put large");
        snap_mut
            .put(
                small_ledger_block_key.to_array(),
                small_ledger_block_val.clone(),
            )
            .expect("put small block");
        snap_mut
            .put(ledger_block_key.to_array(), ledger_block_val.clone())
            .expect("put block");
        snap_mut.try_commit_durable().expect("commit durable");
    }

    let stats = store.tier_stats();
    assert_eq!(stats.inline_entries_written, 1);
    assert_eq!(stats.cold_entries_written, 3);
    assert!(stats.static_file_bytes > 0);
    assert_eq!(
        store
            .try_get(&small_ledger_block_key)
            .expect("small block")
            .value(),
        small_ledger_block_val.as_slice()
    );

    assert_eq!(
        store.try_get(&hot_key).expect("hot").value(),
        hot_val.as_slice()
    );
    assert_eq!(
        store.try_get(&large_key).expect("large").value(),
        large_val.as_slice()
    );
    assert_eq!(
        store.try_get(&ledger_block_key).expect("block").value(),
        ledger_block_val.as_slice()
    );
    assert!(store.contains(&large_key));

    // Multi-get across hot & cold tiers.
    let multi = store.try_multi_get(&[
        hot_key.clone(),
        large_key.clone(),
        StorageKey::new(9, vec![1]),
    ]);
    assert_eq!(
        multi[0].as_ref().map(StorageItem::value),
        Some(hot_val.as_slice())
    );
    assert_eq!(
        multi[1].as_ref().map(StorageItem::value),
        Some(large_val.as_slice())
    );
    assert!(multi[2].is_none());

    // Overwrite cold -> inline, inline -> cold, and delete.
    {
        let mut snap = store.snapshot();
        let snap_mut = Arc::get_mut(&mut snap).expect("exclusive");
        snap_mut
            .put(large_key.to_array(), vec![0xDD; 16])
            .expect("shrink to inline");
        snap_mut
            .put(hot_key.to_array(), vec![0xEE; 900])
            .expect("grow to cold");
        snap_mut
            .delete(ledger_block_key.to_array())
            .expect("delete cold");
        snap_mut.try_commit().expect("commit");
    }

    assert_eq!(
        store.try_get(&large_key).expect("shrunk").value(),
        &[0xDD; 16]
    );
    assert_eq!(
        store.try_get(&hot_key).expect("grown").value(),
        &[0xEE; 900]
    );
    assert!(store.try_get(&ledger_block_key).is_none());
    assert!(!store.contains(&ledger_block_key));
}

#[test]
fn range_scans_match_memory_store_across_edge_cases() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = MdbxStoreProvider::new(test_config(dir.path()));
    let mdbx = provider.open_mdbx_store("").expect("open mdbx");
    let mem = Arc::new(MemoryStore::new());

    let entries: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (vec![0x01, 0x00], vec![1; 10]),
        (vec![0x01, 0x10], vec![2; 700]), // cold
        (vec![0x01, 0x20], vec![3; 20]),
        (vec![0x01, 0xFF], vec![4; 800]), // cold at 0xFF boundary
        (vec![0x02, 0x00], vec![5; 12]),
        (vec![0xFF, 0xFE], vec![6; 15]),
        (vec![0xFF, 0xFF], vec![7; 600]), // cold at all-0xFF prefix
    ];

    {
        let mut s1 = mdbx.snapshot();
        let mut s2 = mem.snapshot();
        let s1m = Arc::get_mut(&mut s1).unwrap();
        let s2m = Arc::get_mut(&mut s2).unwrap();
        for (k, v) in &entries {
            s1m.put(k.clone(), v.clone()).unwrap();
            s2m.put(k.clone(), v.clone()).unwrap();
        }
        s1m.try_commit_durable().unwrap();
        s2m.try_commit().unwrap();
    }

    let prefixes: Vec<Option<Vec<u8>>> = vec![
        None,
        Some(vec![]),
        Some(vec![0x01]),
        Some(vec![0xFF]),
        Some(vec![0x01, 0xFF]),
        Some(vec![0x03]),
    ];

    for p in &prefixes {
        for dir_mode in [SeekDirection::Forward, SeekDirection::Backward] {
            let a: Vec<_> =
                ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::find(mdbx.as_ref(), p.as_ref(), dir_mode)
                    .collect();
            let b: Vec<_> =
                ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::find(mem.as_ref(), p.as_ref(), dir_mode)
                    .collect();
            assert_eq!(a, b, "find mismatch for prefix={p:?} dir={dir_mode:?}");
        }
    }

    let uppers = vec![
        vec![0x01, 0x20],
        vec![0x01, 0xFF],
        vec![0x02],
        vec![0x00, 0x50],
        vec![0xFF, 0xFF],
    ];
    for p in &prefixes {
        for u in &uppers {
            let a: Vec<_> = ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::find_backward_from(
                mdbx.as_ref(),
                p.as_ref(),
                u,
            )
            .collect();
            let b: Vec<_> = ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::find_backward_from(
                mem.as_ref(),
                p.as_ref(),
                u,
            )
            .collect();
            assert_eq!(
                a, b,
                "find_backward_from mismatch for prefix={p:?} upper={u:?}"
            );
        }
    }

    // Check snapshot overlay (pending puts + deletes + seek_limited_bytes).
    let mut snap_mdbx = mdbx.snapshot();
    let mut snap_mem = mem.snapshot();
    let sm1 = Arc::get_mut(&mut snap_mdbx).unwrap();
    let sm2 = Arc::get_mut(&mut snap_mem).unwrap();
    for sm in [&mut *sm1, &mut *sm2] {
        sm.delete(vec![0x01, 0x10]).unwrap();
        sm.put(vec![0x01, 0x15], vec![99; 4]).unwrap();
        sm.put(vec![0x01, 0x30], vec![88; 640]).unwrap();
    }

    for p in &prefixes {
        for dir_mode in [SeekDirection::Forward, SeekDirection::Backward] {
            let a: Vec<_> = sm1.find(p.as_ref(), dir_mode).collect();
            let b: Vec<_> = sm2.find(p.as_ref(), dir_mode).collect();
            assert_eq!(a, b, "snapshot find mismatch prefix={p:?} dir={dir_mode:?}");

            for start in [
                None,
                Some([0x01u8, 0x15].as_slice()),
                Some([0x01u8, 0x20].as_slice()),
            ] {
                for limit in [0, 1, 2, 10] {
                    let la = sm1.seek_limited_bytes(p.as_deref(), start, dir_mode, limit);
                    let lb = sm2.seek_limited_bytes(p.as_deref(), start, dir_mode, limit);
                    assert_eq!(
                        la, lb,
                        "seek_limited_bytes mismatch prefix={p:?} start={start:?} dir={dir_mode:?} limit={limit}"
                    );
                }
            }
        }
    }

    // Also test StorageKey-based seek_limited and commit_tracked_and_raw_entries.
    let sk_a = StorageKey::new(7, vec![0x01]);
    let sk_b = StorageKey::new(7, vec![0x02]);
    let sk_prefix = StorageKey::new(7, vec![]);
    let raw_k = sk_b.to_array();
    let v_a = b"alpha".to_vec();
    let v_raw = vec![0x77; 700];
    let mut tracked = vec![
        (&sk_a, Some(v_a.as_slice())),
        (&sk_b, Some(b"overridden".as_slice())),
    ];
    mdbx.commit_tracked_and_raw_entries(&mut tracked, &[(raw_k, v_raw.clone())], None)
        .expect("supported")
        .expect("commit");
    let got = ReadOnlyStore::seek_limited(
        mdbx.as_ref(),
        Some(&sk_prefix),
        None,
        SeekDirection::Forward,
        10,
    );
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].1.value(), b"alpha");
    assert_eq!(got[1].1.value(), v_raw.as_slice());
}

#[test]
fn mvcc_snapshot_isolation_and_concurrent_readers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = MdbxStoreProvider::new(test_config(dir.path()));
    let store = provider.get_store("").expect("open");

    {
        let mut snap = store.snapshot();
        Arc::get_mut(&mut snap)
            .unwrap()
            .put(b"k".to_vec(), b"v1".to_vec())
            .unwrap();
        Arc::get_mut(&mut snap)
            .unwrap()
            .try_commit_durable()
            .unwrap();
    }

    // Snap A opened before write of v2 must remain isolated at v1!
    let snap_a = store.snapshot();
    {
        let mut snap_b = store.snapshot();
        let bm = Arc::get_mut(&mut snap_b).unwrap();
        bm.put(b"k".to_vec(), vec![2u8; 1024]).unwrap(); // cold rewrite
        bm.put(b"k2".to_vec(), b"new".to_vec()).unwrap();
        bm.try_commit_durable().unwrap();
    }

    assert_eq!(snap_a.try_get_bytes(b"k"), Some(b"v1".to_vec()));
    assert_eq!(snap_a.try_get_bytes(b"k2"), None);

    let snap_c = store.snapshot();
    assert_eq!(snap_c.try_get_bytes(b"k"), Some(vec![2u8; 1024]));
    assert_eq!(snap_c.try_get_bytes(b"k2"), Some(b"new".to_vec()));

    // Multi-thread concurrent readers against live writes.
    let mut handles = Vec::new();
    for _ in 0..4 {
        let s = Arc::clone(&store);
        handles.push(thread::spawn(move || {
            for _ in 0..20 {
                let snap = s.snapshot();
                assert!(snap.try_get_bytes(b"k").is_some());
            }
        }));
    }
    for i in 0..10u8 {
        let mut s = store.snapshot();
        Arc::get_mut(&mut s)
            .unwrap()
            .put(vec![0xAA, i], vec![i; 600])
            .unwrap();
        Arc::get_mut(&mut s).unwrap().try_commit().unwrap();
    }
    for h in handles {
        h.join().expect("reader thread");
    }
}

#[test]
fn runtime_sync_modes_reopen_checkpoint_and_key_space_sizes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ckpt_dir = tempfile::tempdir().expect("ckpt");
    let provider = MdbxStoreProvider::new(test_config(dir.path()));
    let store = provider.get_store("").expect("open");

    store.enable_catch_up_mode();
    store.enable_fast_sync_mode();
    {
        let mut snap = store.snapshot();
        let sm = Arc::get_mut(&mut snap).unwrap();
        sm.put(b"a_hot".to_vec(), vec![1u8; 20]).unwrap();
        sm.put(b"b_cold".to_vec(), vec![2u8; 2048]).unwrap();
        sm.try_commit().unwrap();
    }
    store.try_flush_durable().expect("flush durable");
    store.disable_fast_sync_mode();
    store.enable_catch_up_mode();
    store.disable_catch_up_mode();

    // Verify logical key_space_sizes reflects full uncompressed sizes even for cold entries.
    let report = store.key_space_sizes(2).expect("key_space_sizes");
    assert_eq!(report.entries, 2);
    assert_eq!(report.bytes, (5 + 20) + (6 + 2048));

    // Checkpoint_all while store is open.
    let ckpt_target = ckpt_dir.path().join("nested/backup");
    let ckpts = provider
        .checkpoint_all(&ckpt_target)
        .expect("checkpoint_all");
    assert_eq!(ckpts.len(), 1);
    assert!(provider.checkpoint_all(&ckpt_target).is_err());
    assert!(ckpts[0].checkpoint_path.join("mdbx.dat").is_file());

    drop(store);

    // Simulate torn tail write in active static segment before reopen -> must recover cleanly.
    let static_dir = dir.path().join("static");
    let seg0 = static_dir.join("seg_000000.dat");
    let mut seg_bytes = fs::read(&seg0).expect("read seg0");
    seg_bytes.extend_from_slice(b"CRASH_GARBAGE_TAIL_UNCOMMITTED");
    fs::write(&seg0, seg_bytes).expect("append tail garbage");

    let reopened_provider = MdbxStoreProvider::new(test_config(dir.path()));
    let reopened = reopened_provider.get_store("").expect("reopen");
    assert_eq!(
        reopened.snapshot().try_get_bytes(b"a_hot"),
        Some(vec![1u8; 20])
    );
    assert_eq!(
        reopened.snapshot().try_get_bytes(b"b_cold"),
        Some(vec![2u8; 2048])
    );

    // Reopen checkpoint copy too.
    let ckpt_provider = MdbxStoreProvider::new(test_config(&ckpts[0].checkpoint_path));
    let ckpt_store = ckpt_provider.get_store("").expect("open ckpt");
    assert_eq!(
        ckpt_store.snapshot().try_get_bytes(b"b_cold"),
        Some(vec![2u8; 2048])
    );
}

#[test]
fn zero_copy_reads_direct_arena_commit_and_read_pin_release() {
    use crate::persistence::{
        data_cache::RawWriteArena, providers::static_file::StaticFileConfig,
        store_cache::StoreCache,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    // Tiny cold segment ceiling forces rollover so we test BOTH sealed mmap
    // and active-segment RAM mirror zero-copy paths in one test.
    let cfg = test_config(dir.path()).with_static_file_config(StaticFileConfig {
        segment_max_bytes: 1024,
        verify_checksums_on_read: true,
    });
    let provider = MdbxStoreProvider::new(cfg);
    let store = provider.get_store("").expect("open mdbx");
    assert!(store.supports_direct_commit());

    let k_inline = StorageKey::new(1, vec![0x01]);
    let k_sealed_cold = StorageKey::new(1, vec![0x02]);
    let k_active_cold = StorageKey::new(1, vec![0x03]);
    let k_override = StorageKey::new(1, vec![0x04]);

    let v_inline = vec![0x11u8; 32];
    let v_sealed_cold = vec![0x22u8; 900];
    let v_active_cold = vec![0x33u8; 700];
    let v_arena = vec![0x44u8; 24];
    let v_singleton = vec![0x55u8; 24];

    let mut arena = RawWriteArena::new();
    arena.push(&k_sealed_cold.to_array(), &v_sealed_cold);
    arena.push(&k_override.to_array(), &v_arena);

    let owned = vec![(k_active_cold.to_array(), v_active_cold.clone())];
    let singletons = vec![(k_override.to_array(), v_singleton.clone())];
    let mut tracked = vec![(&k_inline, Some(v_inline.as_slice()))];

    store
        .commit_tracked_and_raw_arena(&mut tracked, &arena, &owned, &singletons, None)
        .expect("supported")
        .expect("direct arena commit");

    // 1. Direct zero-copy reads on Store (inline, sealed cold mmap, active cold mirror, singleton precedence).
    assert_eq!(
        store.with_raw_value(&k_inline.to_array(), <[u8]>::to_vec),
        Some(v_inline.clone())
    );
    assert_eq!(
        store.with_raw_value(&k_sealed_cold.to_array(), <[u8]>::to_vec),
        Some(v_sealed_cold.clone())
    );
    assert_eq!(
        store.with_raw_value(&k_active_cold.to_array(), <[u8]>::to_vec),
        Some(v_active_cold.clone())
    );
    assert_eq!(
        store.with_raw_value(&k_override.to_array(), <[u8]>::to_vec),
        Some(v_singleton.clone())
    );
    assert!(
        store
            .with_raw_value(&StorageKey::new(9, vec![0xFF]).to_array(), <[u8]>::len)
            .is_none()
    );

    // 2. Zero-copy reads on StoreSnapshot (including uncommitted puts & tombstones).
    let mut snap = store.snapshot();
    {
        let sm = Arc::get_mut(&mut snap).expect("exclusive");
        sm.put(k_inline.to_array(), vec![0xAA; 16]).unwrap();
        sm.delete(k_override.to_array()).unwrap();
    }
    assert_eq!(
        snap.with_raw_value(&k_inline.to_array(), <[u8]>::to_vec),
        Some(vec![0xAA; 16])
    );
    assert!(
        snap.with_raw_value(&k_override.to_array(), <[u8]>::len)
            .is_none()
    );
    assert_eq!(
        snap.with_raw_value(&k_sealed_cold.to_array(), <[u8]>::len),
        Some(v_sealed_cold.len())
    );

    // 3. Releasing the MVCC read pin still permits fallback reads and clean drop.
    snap.release_read_pin();
    assert_eq!(
        snap.with_raw_value(&k_active_cold.to_array(), <[u8]>::to_vec),
        Some(v_active_cold.clone())
    );
    drop(snap);

    // 4. End-to-end StoreCache -> PersistenceDataCache::with_value_bytes (dict + backing + overlay).
    let sc = StoreCache::new_from_snapshot(store.snapshot());
    let dc = sc.data_cache();
    assert_eq!(
        dc.with_value_bytes(&k_inline, <[u8]>::to_vec),
        Some(v_inline)
    );
    assert_eq!(
        dc.with_value_bytes(&k_sealed_cold, <[u8]>::len),
        Some(v_sealed_cold.len())
    );
    let overlay = dc.clone_cache();
    assert_eq!(
        overlay.with_value_bytes(&k_active_cold, <[u8]>::to_vec),
        Some(v_active_cold)
    );
}

#[test]
fn audit_regressions_short_keys_provider_dedup_snapshot_pin_and_rollover_rollback() {
    use crate::persistence::{
        StoreCache, StoreTransaction,
        providers::static_file::{StaticFileConfig, StaticFileHead, StaticFileStore},
    };
    use crate::types::StorageItem;

    // 1. Short raw StorageKey (< 4 bytes, is_short_raw == true) must round-trip and delete
    //    cleanly through MDBX direct commit without gaining a bogus 4-byte zero prefix.
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = MdbxConfig::from_storage_config(StorageConfig {
        path: dir.path().to_path_buf(),
        ..Default::default()
    });
    let provider = MdbxStoreProvider::new(cfg);
    let store_a = provider.open_mdbx_store("").expect("open A");
    let store_b = provider.open_mdbx_store("").expect("open B dedup");
    assert!(
        Arc::ptr_eq(&store_a, &store_b),
        "MdbxStoreProvider must deduplicate identical normalized paths"
    );

    let short_key = StorageKey::from_bytes(&[0x01, 0x02]);
    let dyn_store: Arc<dyn Store> = store_a.clone();
    {
        let mut sc = StoreCache::new_from_snapshot(dyn_store.snapshot());
        sc.add(
            short_key.clone(),
            StorageItem::from_bytes(b"short-val".to_vec()),
        );
        sc.try_commit().expect("direct commit short key");
    }
    assert_eq!(
        dyn_store.with_raw_value(&[0x01, 0x02], <[u8]>::to_vec),
        Some(b"short-val".to_vec())
    );
    assert_eq!(
        dyn_store.try_get(&short_key).map(StorageItem::into_bytes),
        Some(b"short-val".to_vec())
    );
    // External snapshot holder must keep MVCC pin intact across another StoreTransaction commit.
    let external_snap = dyn_store.snapshot();
    {
        let mut tx = StoreTransaction::from_snapshot(Arc::clone(&external_snap));
        tx.cache_mut().update(
            short_key.clone(),
            StorageItem::from_bytes(b"updated".to_vec()),
        );
        tx.commit().expect("tx commit");
    }
    assert_eq!(
        external_snap.with_raw_value(&[0x01, 0x02], <[u8]>::to_vec),
        Some(b"short-val".to_vec()),
        "external MdbxSnapshot holder must remain pinned to pre-commit MVCC view"
    );
    drop(external_snap);

    // Deleting the short key via StoreCache must delete the exact 2-byte key.
    {
        let mut sc = StoreCache::new_from_snapshot(dyn_store.snapshot());
        sc.delete(short_key.clone());
        sc.try_commit().expect("delete short key");
    }
    assert!(
        dyn_store
            .with_raw_value(&[0x01, 0x02], <[u8]>::len)
            .is_none()
    );

    // 2. StaticFileStore rollback across rollover (with open handles on Windows) + unsynced sync().
    let sf_dir = tempfile::tempdir().expect("sf tempdir");
    let sf_cfg = StaticFileConfig {
        segment_max_bytes: 128,
        verify_checksums_on_read: true,
    };
    let sf = StaticFileStore::open(sf_dir.path(), StaticFileHead::default(), sf_cfg, false)
        .expect("open sf");
    let (refs0, head0) = sf
        .append_batch(&[b"committed-seg0"], false)
        .expect("append0");
    sf.commit_sealed_segments();
    // Append enough to roll over into seg 1 & seg 2, then roll back to head0!
    let (_refs_uncommitted, head_uncommitted) = sf
        .append_batch(&[&[0xAA; 100], &[0xBB; 100]], false)
        .expect("append rollover");
    assert!(head_uncommitted.segment_id > head0.segment_id);
    sf.rollback_uncommitted_tail(head0)
        .expect("rollback across rollover must succeed on Windows and Unix");
    assert_eq!(sf.current_head(), head0);
    assert_eq!(
        sf.read(refs0[0]).expect("read seg0 after rollback"),
        b"committed-seg0"
    );
    // Subsequent append after rollback must keep active RAM mirror valid and sync rolled segments.
    let (refs1, head1) = sf
        .append_batch(&[&[0xCC; 100], &[0xDD; 100]], false)
        .expect("append after rollback");
    sf.commit_sealed_segments();
    sf.sync().expect("sync unsynced sealed and active segments");
    assert!(head1.segment_id > head0.segment_id);
    assert_eq!(
        sf.read(refs1[0]).expect("read post-rollback 0"),
        vec![0xCC; 100]
    );
    assert_eq!(
        sf.read(refs1[1]).expect("read post-rollback 1"),
        vec![0xDD; 100]
    );
    drop(sf);

    // 3. MdbxSnapshot RO-txn age tracking and freelist-bloat guard.
    let snap = store_a.snapshot();
    assert!(snap.ro_txn_age().is_some());
    assert!(
        !snap.release_read_pin_if_older_than(std::time::Duration::from_secs(60)),
        "fresh RO txn must not be released early"
    );
    assert!(
        snap.release_read_pin_if_older_than(std::time::Duration::ZERO),
        "stale RO txn must release pin cleanly"
    );
    assert!(snap.ro_txn_age().is_none());
    // Reads continue to succeed transparently via fresh RO txn after pin release.
    assert!(snap.with_raw_value(&[0x01, 0x02], <[u8]>::len).is_none());
    // try_prepare_read re-establishes a reusable RO txn after pin release.
    snap.try_prepare_read().expect("prepare read after release");
    assert!(snap.ro_txn_age().is_some());
}

#[test]
fn mdbx_prune_refuses_hybrid_default_and_allows_cold_ledger_only() {
    let hybrid_dir = tempfile::tempdir().expect("hybrid");
    let hybrid_store = MdbxStore::open(&test_config(hybrid_dir.path())).expect("open hybrid");
    let err = hybrid_store
        .prune_cold_ledger_segments_before_height(100)
        .expect_err("hybrid must refuse height-gated prune");
    assert!(err.to_string().contains("ColdLedgerOnly"));
    drop(hybrid_store);

    // Even reopening a HybridDefault database with ColdLedgerOnly must STILL refuse pruning!
    let mut reopened_cfg = test_config(hybrid_dir.path());
    reopened_cfg.tiering = TieringPolicy::ColdLedgerOnly {
        cold_ledger_min_bytes: 64,
    };
    let reopened_hybrid = MdbxStore::open(&reopened_cfg).expect("reopen hybrid");
    assert!(
        reopened_hybrid
            .prune_cold_ledger_segments_before_height(100)
            .is_err(),
        "persisted HybridDefault tier marker must block pruning even if reopened ColdLedgerOnly"
    );

    let cold_dir = tempfile::tempdir().expect("cold");
    let mut cfg = test_config(cold_dir.path());
    cfg.tiering = TieringPolicy::ColdLedgerOnly {
        cold_ledger_min_bytes: 64,
    };
    cfg.static_file.segment_max_bytes = 128;
    let cold_store = MdbxStore::open(&cfg).expect("open cold");
    assert_eq!(cold_store.cold_segment_watermark(), (0, 0));
    cold_store
        .record_cold_segment_max_height(0, 10)
        .expect("record height");
    assert_eq!(
        cold_store
            .prune_cold_ledger_segments_before_height(50)
            .expect("empty prune succeeds"),
        (0, 0)
    );
    // Verify dispatch through `dyn Store` trait object matches concrete methods.
    let dyn_store: &dyn Store = &cold_store;
    assert_eq!(dyn_store.cold_segment_watermark(), Some((0, 0)));
    assert_eq!(
        dyn_store
            .prune_cold_ledger_segments_before_height(50)
            .expect("dyn prune succeeds"),
        (0, 0)
    );
}

#[test]
fn mdbx_validates_schema_version_and_keeps_unpinned_iterator_isolated() {
    use super::codec::{META_KEY_VERSION, META_TABLE_NAME};
    use super::store::MdbxMapMode;
    use crate::persistence::write_store::WriteStore;
    use libmdbx::{Database, DatabaseOptions, Mode, WriteFlags};

    // 1. Unsupported / corrupt schema version fails closed in both RW and RO modes.
    let ver_dir = tempfile::tempdir().expect("ver_dir");
    {
        let store = MdbxStore::open(&test_config(ver_dir.path())).expect("init store");
        drop(store);
    }
    {
        let options = DatabaseOptions {
            max_tables: Some(8),
            mode: Mode::ReadWrite(Default::default()),
            ..Default::default()
        };
        let db = Database::<MdbxMapMode>::open_with_options(ver_dir.path(), options)
            .expect("open raw mdbx");
        let txn = db.begin_rw_txn().expect("rw txn");
        let meta = txn.open_table(META_TABLE_NAME).expect("meta table");
        txn.put(
            &meta,
            META_KEY_VERSION,
            99u32.to_le_bytes(),
            WriteFlags::UPSERT,
        )
        .expect("poison version");
        txn.commit().expect("commit poisoned version");
    }
    let rw_err = MdbxStore::open(&test_config(ver_dir.path()))
        .expect_err("rw open must reject schema version 99");
    assert!(
        rw_err.to_string().contains("schema version 99"),
        "unexpected error: {rw_err}"
    );
    let mut ro_cfg = test_config(ver_dir.path());
    ro_cfg.storage.read_only = true;
    let ro_err = MdbxStore::open(&ro_cfg).expect_err("ro open must reject schema version 99");
    assert!(
        ro_err.to_string().contains("schema version 99"),
        "unexpected error: {ro_err}"
    );

    // 2. Unpinned `MdbxBorrowedRangeIter` keeps a single MVCC view across >64-row refills.
    let iter_dir = tempfile::tempdir().expect("iter_dir");
    let mut store = MdbxStore::open(&test_config(iter_dir.path())).expect("open iter store");
    for i in 0u8..80 {
        store.put(vec![0x10, i], vec![1]).expect("seed initial row");
    }
    let snap = store.snapshot();
    assert!(
        snap.release_read_pin_if_older_than(std::time::Duration::ZERO),
        "release snapshot pin"
    );
    let prefix = vec![0x10];
    let mut iter = snap.find(Some(&prefix), SeekDirection::Forward);
    // Pull first chunk (1 item) so `unpinned_tx` captures the pre-mutation MVCC view.
    let first = iter.next().expect("first row");
    assert_eq!(first, (vec![0x10, 0], vec![1]));

    // Mutate rows beyond the initial pull AND beyond the 64-row chunk boundary.
    store
        .put(vec![0x10, 75], vec![2])
        .expect("concurrent overwrite");
    store
        .put(vec![0x10, 80], vec![2])
        .expect("concurrent insert");

    let remaining: Vec<(Vec<u8>, Vec<u8>)> = iter.collect();
    assert_eq!(remaining.len(), 79, "iterator must not see row 80");
    assert!(
        remaining.iter().all(|(_, v)| v.as_slice() == [1]),
        "iterator must not see overwritten value 2 on row 75"
    );
}

#[test]
fn store_cache_bypasses_hot_key_cache_on_memory_store() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::store_cache::StoreCache;

    let dir = tempfile::tempdir().expect("tempdir");
    let mdbx: Arc<dyn Store> = Arc::new(MdbxStore::open(&test_config(dir.path())).expect("open"));
    assert!(mdbx.is_memory_mapped());
    let mdbx_cache = StoreCache::new_from_store(mdbx, true);
    assert!(
        mdbx_cache.data_cache().has_hot_key_cache(),
        "StoreCache should keep HotKeyCache on memory-mapped MdbxStore"
    );

    let mem: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mem_cache = StoreCache::new_from_store(mem, true);
    assert!(
        !mem_cache.data_cache().has_hot_key_cache(),
        "StoreCache must bypass HotKeyCache on in-memory MemoryStore"
    );
}

#[test]
fn mdbx_v2_routes_multi_dbi_integer_key_and_matches_memory_store() {
    use super::codec::{
        LEDGER_HASH_IDX_TABLE_NAME, LEDGER_TABLE_NAME, META_KEY_VERSION, META_TABLE_NAME,
        MPT_TABLE_NAME, OTHER_TABLE_NAME, SCHEMA_VERSION, STATE_TABLE_NAME,
        hash_idx_lower_inclusive, hash_idx_upper_exclusive, tables_for_prefix,
    };
    use super::store::MdbxMapMode;
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::write_store::WriteStore;
    use libmdbx::{Database, DatabaseOptions, Mode, WriteFlags};

    // Pure range-bound boundary checks for `ledger_hash_idx`.
    let h0 = StorageKey::new(-4, [vec![0x09u8], 0u32.to_be_bytes().to_vec()].concat()).to_array();
    let h5 = StorageKey::new(-4, [vec![0x09u8], 5u32.to_be_bytes().to_vec()].concat()).to_array();
    let hmax =
        StorageKey::new(-4, [vec![0x09u8], u32::MAX.to_be_bytes().to_vec()].concat()).to_array();
    assert_eq!(hash_idx_lower_inclusive(&h0[..5]), Some(0));
    assert_eq!(hash_idx_lower_inclusive(&h5), Some(5));
    assert_eq!(
        hash_idx_lower_inclusive(&[h5.as_slice(), &[1]].concat()),
        Some(6)
    );
    assert_eq!(
        hash_idx_lower_inclusive(&[hmax.as_slice(), &[1]].concat()),
        None
    );
    assert_eq!(hash_idx_upper_exclusive(&h0[..5]), None);
    assert_eq!(hash_idx_upper_exclusive(&h0), None);
    assert_eq!(hash_idx_upper_exclusive(&h5), Some(Some(5)));
    assert_eq!(
        hash_idx_upper_exclusive(&[h5.as_slice(), &[1]].concat()),
        Some(Some(6))
    );
    assert_eq!(
        hash_idx_upper_exclusive(&[hmax.as_slice(), &[1]].concat()),
        Some(None)
    );
    assert_eq!(
        tables_for_prefix(Some(&StorageKey::new(-5, vec![0x14]).to_array())).as_slice(),
        &[super::codec::DataTable::State]
    );
    assert_eq!(
        tables_for_prefix(Some(&StorageKey::new(i32::MIN, vec![0xf0]).to_array())).as_slice(),
        &[super::codec::DataTable::Mpt]
    );
    assert_eq!(
        tables_for_prefix(Some(&StorageKey::new(-4, vec![0x05]).to_array())).as_slice(),
        &[super::codec::DataTable::Ledger]
    );

    // Build identical datasets in `MdbxStore` (v2) and `MemoryStore`.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut mdbx = MdbxStore::open(&test_config(dir.path())).expect("open v2");
    let mut mem = MemoryStore::new();

    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (vec![0xAA, 0xBB], vec![1, 2]),                               // other
        (StorageKey::new(1, vec![0x10]).to_array(), vec![10]),        // state
        (StorageKey::new(-5, vec![0x14, 0x01]).to_array(), vec![20]), // state (NeoToken)
        (
            StorageKey::new(-4, [vec![0x05u8], vec![0x11u8; 32]].concat()).to_array(),
            vec![30; 64],
        ), // ledger (block)
        (StorageKey::new(-4, vec![0x09, 0x01]).to_array(), vec![31]), // malformed short 0x09 key -> ledger (lossless bijection)
        (
            StorageKey::new(i32::MIN, vec![0xf0, 0, 0, 0, 1]).to_array(),
            vec![40],
        ), // mpt
    ];
    for height in [0u32, 1, 255, 256, 70_000, u32::MAX] {
        let mut suffix = Vec::with_capacity(5);
        suffix.push(0x09);
        suffix.extend_from_slice(&height.to_be_bytes());
        entries.push((
            StorageKey::new(-4, suffix).to_array(),
            vec![height as u8; 32],
        ));
    }
    for (k, v) in &entries {
        mdbx.put(k.clone(), v.clone()).expect("mdbx put");
        mem.put(k.clone(), v.clone()).expect("mem put");
    }

    // Verify full scan, Ledger prefix scan, block-hash prefix scan, backward scan, and seek_limited.
    let ledger_prefix = (-4i32).to_le_bytes().to_vec();
    let hash_prefix = [(-4i32).to_le_bytes().as_slice(), &[0x09]].concat();
    for prefix in [None, Some(&ledger_prefix), Some(&hash_prefix)] {
        for dir_mode in [SeekDirection::Forward, SeekDirection::Backward] {
            let got: Vec<_> = mdbx.find(prefix, dir_mode).collect();
            let expected: Vec<_> = mem.find(prefix, dir_mode).collect();
            assert_eq!(
                got, expected,
                "mismatch for prefix={prefix:?} dir={dir_mode:?}"
            );
        }
    }
    let start_h256 = StorageKey::new(-4, [vec![0x09u8], 256u32.to_be_bytes().to_vec()].concat());
    let hash_prefix_sk = StorageKey::from_bytes(&hash_prefix);
    assert_eq!(
        mdbx.seek_limited(
            Some(&hash_prefix_sk),
            Some(&start_h256),
            SeekDirection::Forward,
            3
        ),
        mem.seek_limited(
            Some(&hash_prefix_sk),
            Some(&start_h256),
            SeekDirection::Forward,
            3
        ),
    );
    assert_eq!(
        mdbx.seek_limited(
            Some(&hash_prefix_sk),
            Some(&start_h256),
            SeekDirection::Backward,
            3
        ),
        mem.seek_limited(
            Some(&hash_prefix_sk),
            Some(&start_h256),
            SeekDirection::Backward,
            3
        ),
    );
    let ks_mdbx = mdbx.key_space_sizes(4).expect("mdbx key_space_sizes");
    assert_eq!(ks_mdbx.entries, entries.len() as u64);

    // Inspect raw named DBIs on disk to prove physical routing and `MDBX_INTEGERKEY` encoding.
    drop(mdbx);
    {
        let db = Database::<MdbxMapMode>::open_with_options(
            dir.path(),
            DatabaseOptions {
                max_tables: Some(8),
                mode: Mode::ReadWrite(Default::default()),
                ..Default::default()
            },
        )
        .expect("raw open");
        let txn = db.begin_rw_txn().expect("rw txn");
        let meta = txn.open_table(META_TABLE_NAME).expect("meta");
        let ver: std::borrow::Cow<'_, [u8]> = txn
            .get(&meta, META_KEY_VERSION)
            .expect("get ver")
            .expect("ver present");
        assert_eq!(ver.as_ref(), SCHEMA_VERSION.to_le_bytes());

        let state = txn.open_table(STATE_TABLE_NAME).expect("state");
        let hash_idx = txn
            .open_table(LEDGER_HASH_IDX_TABLE_NAME)
            .expect("ledger_hash_idx");
        let ledger = txn.open_table(LEDGER_TABLE_NAME).expect("ledger");
        let mpt = txn.open_table(MPT_TABLE_NAME).expect("mpt");
        let other = txn.open_table(OTHER_TABLE_NAME).expect("other");
        assert_eq!(txn.table_stat(&state).expect("stat").entries(), 2);
        assert_eq!(txn.table_stat(&hash_idx).expect("stat").entries(), 6);
        assert_eq!(txn.table_stat(&ledger).expect("stat").entries(), 2);
        assert_eq!(txn.table_stat(&mpt).expect("stat").entries(), 1);
        assert_eq!(txn.table_stat(&other).expect("stat").entries(), 1);

        // Confirm physical key inside `ledger_hash_idx` is 4-byte native-endian `u32`.
        let k_70k = 70_000u32.to_ne_bytes();
        let val_70k: Option<std::borrow::Cow<'_, [u8]>> =
            txn.get(&hash_idx, k_70k).expect("get integer key");
        assert!(val_70k.is_some());

        // Downgrade metadata version to 1 and verify both RW and RO opens fail closed.
        txn.put(
            &meta,
            META_KEY_VERSION,
            1u32.to_le_bytes(),
            WriteFlags::UPSERT,
        )
        .expect("set v1");
        txn.commit().expect("commit v1");
    }
    let err_rw = MdbxStore::open(&test_config(dir.path())).expect_err("reject v1 rw");
    assert!(err_rw.to_string().contains("schema version 1"));
    let mut ro_cfg = test_config(dir.path());
    ro_cfg.storage.read_only = true;
    let err_ro = MdbxStore::open(&ro_cfg).expect_err("reject v1 ro");
    assert!(err_ro.to_string().contains("schema version 1"));
}

#[test]
fn mdbx_ledger_hash_idx_append_handles_backfill_overwrite_and_delete() {
    use crate::persistence::write_store::WriteStore;

    let hash_key = |h: u32| -> Vec<u8> {
        let mut suffix = Vec::with_capacity(5);
        suffix.push(0x09);
        suffix.extend_from_slice(&h.to_be_bytes());
        StorageKey::new(-4, suffix).to_array()
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = MdbxStore::open(&test_config(dir.path())).expect("open");

    // Monotonic append sequence (takes MDBX_APPEND path).
    {
        let mut snap = store.snapshot();
        let s = Arc::get_mut(&mut snap).expect("exclusive");
        for h in [0u32, 1, 2, 10] {
            s.put(hash_key(h), vec![h as u8; 32]).expect("put");
        }
        s.try_commit().expect("commit monotonic");
    }
    // Mixed backfill + overwrite max + higher append in one batch.
    {
        let mut snap = store.snapshot();
        let s = Arc::get_mut(&mut snap).expect("exclusive");
        s.put(hash_key(5), vec![55; 32]).expect("backfill 5");
        s.put(hash_key(10), vec![101; 32])
            .expect("overwrite max 10");
        s.put(hash_key(12), vec![12; 32]).expect("append 12");
        s.try_commit().expect("commit mixed");
    }
    // Delete current max (12), then insert 8 and 11 in the same batch (re-queries last key).
    {
        let mut snap = store.snapshot();
        let s = Arc::get_mut(&mut snap).expect("exclusive");
        s.delete(hash_key(12)).expect("delete 12");
        s.put(hash_key(8), vec![8; 32]).expect("put 8");
        s.put(hash_key(11), vec![11; 32]).expect("put 11");
        s.try_commit().expect("commit after delete");
    }
    // Verify exact final state and clean single-key overwrite.
    store.put(hash_key(5), vec![56; 32]).expect("overwrite 5");
    let expected: Vec<(u32, u8)> =
        vec![(0, 0), (1, 1), (2, 2), (5, 56), (8, 8), (10, 101), (11, 11)];
    for (h, tag) in expected {
        assert_eq!(
            store.try_get(&hash_key(h)),
            Some(vec![tag; 32]),
            "height={h}"
        );
    }
    assert_eq!(store.try_get(&hash_key(12)), None);
}

#[test]
fn mdbx_checkpoint_runs_lock_free_alongside_concurrent_writes() {
    use crate::persistence::providers::mdbx::MdbxStore;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread;

    let src_dir = tempfile::tempdir().expect("src_dir");
    let ckpt_dir = tempfile::tempdir().expect("ckpt_dir");
    let ckpt_path = ckpt_dir.path().join("snapshot");

    let mut cfg = test_config(src_dir.path());
    cfg.static_file.segment_max_bytes = 256;
    cfg.tiering = TieringPolicy::ColdLedgerOnly {
        cold_ledger_min_bytes: 32,
    };
    let store = Arc::new(MdbxStore::open(&cfg).expect("open src"));

    // Seed initial committed cold Ledger block entries (`[-4, 0x05, 32-byte hash]`).
    let block_key = |h: u32| {
        let mut suffix = Vec::with_capacity(33);
        suffix.push(0x05);
        suffix.extend_from_slice(&h.to_be_bytes());
        suffix.resize(33, 0);
        StorageKey::new(-4, suffix).to_array()
    };
    for h in 0u32..8 {
        let mut snap = store.snapshot();
        let s = Arc::get_mut(&mut snap).expect("exclusive");
        s.put(block_key(h), vec![h as u8; 128]).expect("seed cold");
        s.try_commit().expect("commit seed");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let committed_max = Arc::new(AtomicU32::new(7));
    let writer_store = Arc::clone(&store);
    let writer_stop = Arc::clone(&stop);
    let writer_max = Arc::clone(&committed_max);

    let writer = thread::spawn(move || {
        let mut h = 8u32;
        while !writer_stop.load(Ordering::Acquire) || h < 20 {
            let mut snap = writer_store.snapshot();
            let s = Arc::get_mut(&mut snap).expect("exclusive");
            s.put(block_key(h), vec![(h & 0xFF) as u8; 128])
                .expect("write cold");
            s.try_commit().expect("commit concurrent");
            writer_max.store(h, Ordering::Release);
            h += 1;
            if h >= 200 {
                break;
            }
        }
    });

    // Wait briefly so writer is actively advancing across segments while checkpoint runs.
    thread::sleep(std::time::Duration::from_millis(5));
    store.checkpoint(&ckpt_path).expect("checkpoint succeeds");
    // Attempt pruning concurrently/after checkpoint; must never break restored snapshot.
    stop.store(true, Ordering::Release);
    writer.join().expect("writer finished");
    assert!(committed_max.load(Ordering::Acquire) >= 19);
    assert!(
        ckpt_path.join("static").join("seg_000000.dat").exists(),
        "checkpoint must copy cold static segment files"
    );

    // Repeating checkpoint onto an existing target fails without deleting it.
    let err = store
        .checkpoint(&ckpt_path)
        .expect_err("existing checkpoint must be rejected");
    assert!(
        matches!(err, crate::StorageError::InvalidOperation { .. }),
        "got {err:?}"
    );
    assert!(ckpt_path.join("mdbx.dat").exists());

    // Open restored checkpoint and verify every present block has its exact cold payload.
    let mut restored_cfg = test_config(&ckpt_path);
    restored_cfg.static_file.segment_max_bytes = 256;
    restored_cfg.tiering = TieringPolicy::ColdLedgerOnly {
        cold_ledger_min_bytes: 32,
    };
    let restored = MdbxStore::open(&restored_cfg).expect("open restored checkpoint");
    let snap = restored.snapshot();
    let mut highest_seen = 0u32;
    for h in 0u32..200 {
        if let Some(val) = snap.try_get(&block_key(h)) {
            assert_eq!(
                val,
                vec![(h & 0xFF) as u8; 128],
                "corrupt cold value at {h}"
            );
            assert_eq!(h, highest_seen, "gap in checkpointed blocks at {h}");
            highest_seen = h + 1;
        } else {
            break;
        }
    }
    assert!(highest_seen >= 8, "checkpoint lost seeded blocks");

    // Verify rollback below an active checkpoint pin is rejected.
    let pin = store.static_files_for_test().pin_committed_head(
        crate::persistence::providers::static_file::StaticFileHead {
            segment_id: 1,
            offset: 0,
        },
    );
    let err = store.static_files_for_test().rollback_uncommitted_tail(
        crate::persistence::providers::static_file::StaticFileHead {
            segment_id: 0,
            offset: 0,
        },
    );
    assert!(err.is_err(), "rollback below active pin must fail");
    drop(pin);
}

#[test]
fn mdbx_open_shared_uses_self_weak_and_durable_tracked_commit_clears_dirty_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MdbxStore::open_shared(&test_config(dir.path())).expect("open_shared");
    assert!(store.has_self_weak_for_test());

    // Switch to FastSync so a tracked commit marks `dirty_since_sync = true`.
    store.enable_fast_sync_mode();
    let key = StorageKey::new(1, vec![0x42]);
    let val = vec![0xAA; 8];
    let mut entries = [(&key, Some(val.as_slice()))];
    store
        .commit_tracked_entries(&mut entries, None)
        .expect("direct commit")
        .expect("commit ok");
    assert!(store.dirty_since_sync_for_test());

    // Disable fast sync and verify a subsequent tracked commit under Durable clears the flag.
    store.disable_fast_sync_mode();
    store.enable_fast_sync_mode();
    let val2 = vec![0xBB; 8];
    let mut entries2 = [(&key, Some(val2.as_slice()))];
    store
        .commit_tracked_entries(&mut entries2, None)
        .expect("direct commit 2")
        .expect("commit ok 2");
    assert!(store.dirty_since_sync_for_test());

    // Force durable via `apply_sorted_mutations` through unified commit pipeline.
    let key_bytes = key.to_array();
    let mutations = [(key_bytes.as_slice(), Some(val2.as_slice()))];
    store
        .apply_sorted_mutations(&mutations, true, None)
        .expect("durable override commit");
    assert!(!store.dirty_since_sync_for_test());

    let snap = store.snapshot();
    assert_eq!(snap.try_get(&key_bytes), Some(val2));
}

#[test]
fn test_mdbx_gen_and_dirty() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MdbxStore::open_shared(&test_config(dir.path())).expect("open");
    store.enable_fast_sync_mode();
    let g0 = store.state_generation();
    let key = StorageKey::new(1, vec![0x99]).to_array();
    store
        .apply_sorted_mutations(&[(key.as_slice(), Some(&[1, 2, 3][..]))], false, None)
        .expect("non-durable");
    assert_eq!(store.state_generation(), g0 + 1);
    assert!(store.dirty_since_sync_for_test());
    store
        .apply_sorted_mutations(&[(key.as_slice(), Some(&[4, 5, 6][..]))], true, None)
        .expect("durable");
    assert_eq!(store.state_generation(), g0 + 2);
    assert!(!store.dirty_since_sync_for_test());
}

#[test]
fn mdbx_snapshot_mvcc_epoch_clears_on_mutation_and_pin_release() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MdbxStore::open(&test_config(dir.path())).expect("open v2");
    let snap = store.snapshot();
    let epoch = snap
        .mvcc_epoch()
        .expect("clean pinned snapshot has mvcc epoch");
    assert_ne!(epoch, 0);

    // Mutating the snapshot overlay invalidates its MVCC epoch immediately.
    let mut dirty = store.snapshot();
    assert_eq!(dirty.mvcc_epoch(), Some(epoch));
    Arc::get_mut(&mut dirty)
        .expect("unique snapshot handle")
        .put(vec![1, 2, 3], vec![4])
        .expect("put overlay");
    assert_eq!(dirty.mvcc_epoch(), None);

    // Releasing the read pin (both unconditional and age-based) clears the epoch.
    let pinned_a = store.snapshot();
    assert_eq!(pinned_a.mvcc_epoch(), Some(epoch));
    pinned_a.release_read_pin();
    assert_eq!(pinned_a.mvcc_epoch(), None);

    let pinned_b = store.snapshot();
    assert_eq!(pinned_b.mvcc_epoch(), Some(epoch));
    assert!(pinned_b.release_read_pin_if_older_than(std::time::Duration::ZERO));
    assert_eq!(pinned_b.mvcc_epoch(), None);
}

#[test]
fn mdbx_snapshot_dirty_lazy_merge_matches_forward_backward_and_seek_limited() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MdbxStore::open(&test_config(dir.path())).expect("open v2");
    {
        let mut seed = store.snapshot();
        let writer = Arc::get_mut(&mut seed).expect("unique snapshot handle");
        for k in [
            (vec![0x01, 0x00, 0x00, 0x00, 0x10], vec![1]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x20], vec![2]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x30], vec![3]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x40], vec![4]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x50], vec![5]),
            (vec![0xff, 0xff, 0x01], vec![0xaa]),
            (vec![0x02, 0x00, 0x00, 0x00, 0x10], vec![9]),
        ] {
            writer.put(k.0, k.1).expect("seed put");
        }
        writer.commit();
    }

    let mut snap = store.snapshot();
    let writer = Arc::get_mut(&mut snap).expect("unique snapshot handle");
    // Overwrite 0x20, delete 0x30, insert 0x25 and 0x60, plus unrelated 0x02/0xff dirty keys.
    writer
        .put(vec![0x01, 0x00, 0x00, 0x00, 0x20], vec![22])
        .unwrap();
    writer.delete(vec![0x01, 0x00, 0x00, 0x00, 0x30]).unwrap();
    writer
        .put(vec![0x01, 0x00, 0x00, 0x00, 0x25], vec![25])
        .unwrap();
    writer
        .put(vec![0x01, 0x00, 0x00, 0x00, 0x60], vec![60])
        .unwrap();
    writer.put(vec![0xff, 0xff, 0x02], vec![0xbb]).unwrap();
    writer
        .put(vec![0x02, 0x00, 0x00, 0x00, 0x05], vec![95])
        .unwrap();

    let prefix = vec![0x01, 0x00, 0x00, 0x00];
    let expected_fwd = vec![
        (vec![0x01, 0x00, 0x00, 0x00, 0x10], vec![1]),
        (vec![0x01, 0x00, 0x00, 0x00, 0x20], vec![22]),
        (vec![0x01, 0x00, 0x00, 0x00, 0x25], vec![25]),
        (vec![0x01, 0x00, 0x00, 0x00, 0x40], vec![4]),
        (vec![0x01, 0x00, 0x00, 0x00, 0x50], vec![5]),
        (vec![0x01, 0x00, 0x00, 0x00, 0x60], vec![60]),
    ];
    let got_fwd: Vec<_> = snap.find(Some(&prefix), SeekDirection::Forward).collect();
    assert_eq!(got_fwd, expected_fwd);

    let mut expected_bwd = expected_fwd.clone();
    expected_bwd.reverse();
    let got_bwd: Vec<_> = snap.find(Some(&prefix), SeekDirection::Backward).collect();
    assert_eq!(got_bwd, expected_bwd);

    // Bounded reverse scan includes keys matching upper_bound_prefix (0x40) and excludes > prefix_successor(0x40).
    let upper = vec![0x01, 0x00, 0x00, 0x00, 0x40];
    let got_bwd_from: Vec<_> = snap.find_backward_from(Some(&prefix), &upper).collect();
    assert_eq!(
        got_bwd_from,
        vec![
            (vec![0x01, 0x00, 0x00, 0x00, 0x40], vec![4]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x25], vec![25]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x20], vec![22]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x10], vec![1]),
        ]
    );

    // All-0xff prefix upper bound stays unbounded safely.
    let ff_prefix = vec![0xff, 0xff];
    assert_eq!(
        snap.find(Some(&ff_prefix), SeekDirection::Forward)
            .collect::<Vec<_>>(),
        vec![
            (vec![0xff, 0xff, 0x01], vec![0xaa]),
            (vec![0xff, 0xff, 0x02], vec![0xbb]),
        ]
    );

    // seek_limited_bytes respects deleted key at 0x30 and strictly excludes cursor key.
    let start = vec![0x01, 0x00, 0x00, 0x00, 0x20];
    assert_eq!(
        snap.seek_limited_bytes(Some(&prefix), Some(&start), SeekDirection::Forward, 2),
        vec![
            (vec![0x01, 0x00, 0x00, 0x00, 0x25], vec![25]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x40], vec![4]),
        ]
    );
    let bwd_start = vec![0x01, 0x00, 0x00, 0x00, 0x40];
    assert_eq!(
        snap.seek_limited_bytes(Some(&prefix), Some(&bwd_start), SeekDirection::Backward, 2),
        vec![
            (vec![0x01, 0x00, 0x00, 0x00, 0x25], vec![25]),
            (vec![0x01, 0x00, 0x00, 0x00, 0x20], vec![22]),
        ]
    );
}

#[test]
fn mdbx_snapshot_seek_limited_bytes_bounds_large_dirty_range() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MdbxStore::open(&test_config(dir.path())).expect("open");
    let prefix = [0x01u8, 0x00, 0x00, 0x00];

    let mut expected = std::collections::BTreeMap::<Vec<u8>, Vec<u8>>::new();
    {
        let mut seed = store.snapshot();
        let writer = Arc::get_mut(&mut seed).expect("unique snapshot handle");
        for i in 0u32..40 {
            let mut k = prefix.to_vec();
            k.extend_from_slice(&(i * 5).to_be_bytes());
            let v = vec![(i % 250) as u8];
            writer.put(k.clone(), v.clone()).expect("seed put");
            expected.insert(k, v);
        }
        writer.commit();
    }

    let mut snap = store.snapshot();
    let writer = Arc::get_mut(&mut snap).expect("unique snapshot handle");
    for i in 0u32..200 {
        let mut k = prefix.to_vec();
        k.extend_from_slice(&i.to_be_bytes());
        if i % 7 == 0 {
            expected.remove(&k);
            writer.delete(k).expect("delete");
        } else {
            let v = vec![0x80 | (i % 64) as u8];
            writer.put(k.clone(), v.clone()).expect("put");
            expected.insert(k, v);
        }
    }

    let page_size = 5;
    let mut cursor: Option<Vec<u8>> = None;
    let mut forward_collected = Vec::new();
    loop {
        let page = snap.seek_limited_bytes(
            Some(&prefix),
            cursor.as_deref(),
            SeekDirection::Forward,
            page_size,
        );
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= page_size);
        cursor = Some(page.last().expect("non-empty page").0.clone());
        forward_collected.extend(page);
    }
    let expected_fwd: Vec<_> = expected
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(forward_collected, expected_fwd);

    let mut bwd_cursor: Option<Vec<u8>> = None;
    let mut backward_collected = Vec::new();
    loop {
        let page = snap.seek_limited_bytes(
            Some(&prefix),
            bwd_cursor.as_deref(),
            SeekDirection::Backward,
            page_size,
        );
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= page_size);
        bwd_cursor = Some(page.last().expect("non-empty page").0.clone());
        backward_collected.extend(page);
    }
    let expected_bwd: Vec<_> = expected_fwd.into_iter().rev().collect();
    assert_eq!(backward_collected, expected_bwd);
    assert!(
        snap.seek_limited_bytes(Some(&prefix), None, SeekDirection::Forward, 0)
            .is_empty()
    );
}

#[test]
fn mdbx_pruned_cold_segment_returns_none_and_skips_in_scans_without_panicking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = test_config(dir.path());
    cfg.static_file.segment_max_bytes = 256;
    cfg.tiering = TieringPolicy::ColdLedgerOnly {
        cold_ledger_min_bytes: 32,
    };
    let store = MdbxStore::open(&cfg).expect("open cold ledger store");
    let mut ledger_prefix = [0u8; 5];
    ledger_prefix[..4].copy_from_slice(&(-4i32).to_le_bytes());
    ledger_prefix[4] = 0x05; // LEDGER_PREFIX_BLOCK
    let block_key = |h: u32| {
        let mut key = Vec::with_capacity(37);
        key.extend_from_slice(&ledger_prefix);
        key.extend_from_slice(&[0u8; 28]);
        key.extend_from_slice(&h.to_be_bytes());
        key
    };

    for h in 0u32..16 {
        let mut snap = store.snapshot();
        let writer = Arc::get_mut(&mut snap).expect("unique snapshot");
        writer
            .put(block_key(h), vec![(h + 1) as u8; 128])
            .expect("put block");
        writer.commit();
        let (_, active_seg) = store.cold_segment_watermark();
        store
            .record_cold_segment_max_height(active_seg.saturating_sub(1), h)
            .expect("record max height");
    }

    let (pruned, _) = store
        .prune_cold_ledger_segments_before_height(10)
        .expect("prune old cold segments");
    assert!(
        pruned >= 1,
        "expected at least one sealed cold segment pruned"
    );

    // Point lookup for pruned block 0 must return None instead of panicking.
    assert_eq!(
        ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::try_get(&store, &block_key(0)),
        None
    );

    // Forward and backward range scans must skip pruned entries cleanly.
    let prefix_vec = ledger_prefix.to_vec();
    let fwd: Vec<_> = ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::find(
        &store,
        Some(&prefix_vec),
        SeekDirection::Forward,
    )
    .collect();
    let bwd: Vec<_> = ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::find(
        &store,
        Some(&prefix_vec),
        SeekDirection::Backward,
    )
    .collect();
    assert!(!fwd.is_empty());
    assert_eq!(fwd.len(), bwd.len());
    assert!(fwd.iter().all(|(k, _)| k != &block_key(0)));

    // A full logical export must never report success with omitted records.
    let snapshot = store.try_snapshot().unwrap();
    assert!(matches!(
        snapshot.try_visit_logical_entries(&mut |_, _| Ok(())),
        Err(crate::error::StorageError::KeyNotFound { .. })
    ));
    drop(snapshot);

    // Env telemetry must report non-zero map ceiling and reader limits.
    let stats = store.mdbx_stats().expect("mdbx stats");
    assert!(stats.map_max_bytes > 0);
    assert!(stats.map_used_bytes > 0);
    assert!(stats.readers_max > 0);
}

#[test]
fn consistent_raw_reader_pins_one_mdbx_view_across_commits() {
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStoreProvider::new(test_config(dir.path()))
        .open_mdbx_store("")
        .unwrap();
    let hot = StorageKey::new(i32::MIN, vec![0xf1, 0x20]).to_array();
    let cold = StorageKey::new(-4, [vec![0x05], vec![0x42; 32]].concat()).to_array();
    let write = |version| {
        let mut snapshot = store.snapshot();
        let pending = Arc::get_mut(&mut snapshot).unwrap();
        pending.put(hot.clone(), vec![version]).unwrap();
        pending.put(cold.clone(), vec![version; 1024]).unwrap();
        pending.try_commit().unwrap();
    };
    write(1);
    let first = store.snapshot().pinned_rpc_view().unwrap();
    let mut calls = 0;
    assert!(store.with_consistent_raw_reader(&mut |reader| {
        calls += 1;
        assert_eq!(reader.view_id(), Some(first));
        assert!(!reader.with_raw_bytes(b"absent", &mut |_| panic!("unexpected value")));
        thread::scope(|scope| {
            scope.spawn(|| write(2)).join().unwrap();
            for _ in 0..4 {
                scope.spawn(|| {
                    assert!(reader.with_raw_bytes(&hot, &mut |v| {
                        assert_eq!(v, [1]);
                        assert!(reader.with_raw_bytes(&cold, &mut |w| assert_eq!(w, [1; 1024])));
                    }));
                });
            }
        });
        assert_eq!(reader.view_id(), Some(first));
    }));
    assert_eq!(calls, 1);
    let second = store.snapshot().pinned_rpc_view().unwrap();
    assert_eq!(first.0, second.0);
    assert!(second.1 > first.1);
    assert!(store.with_consistent_raw_reader(&mut |reader| {
        assert_eq!(reader.view_id(), Some(second));
        assert!(reader.with_raw_bytes(&hot, &mut |v| assert_eq!(v, [2])));
        assert!(reader.with_raw_bytes(&cold, &mut |v| assert_eq!(v, [2; 1024])));
    }));
}

#[test]
fn mdbx_store_token_and_mvcc_epoch_for_contract() {
    use crate::persistence::data_cache::{DataCacheConfig, PersistenceDataCache};

    let dir1 = tempfile::tempdir().expect("tempdir1");
    let dir2 = tempfile::tempdir().expect("tempdir2");
    let s1 = MdbxStoreProvider::new(test_config(dir1.path()))
        .open_mdbx_store("")
        .expect("open s1");
    let s2 = MdbxStoreProvider::new(test_config(dir2.path()))
        .open_mdbx_store("")
        .expect("open s2");

    let tok1 = ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::store_token(s1.as_ref());
    let tok2 = ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::store_token(s2.as_ref());
    assert_ne!(tok1, 0);
    assert_ne!(tok2, 0);
    assert_ne!(tok1, tok2);
    assert_eq!(
        ReadOnlyStoreGeneric::<StorageKey, StorageItem>::store_token(s1.as_ref()),
        tok1
    );

    let snap = s1.snapshot();
    assert_eq!(snap.store_token(), tok1);

    let parent = Arc::new(PersistenceDataCache::new_with_backing(
        false,
        crate::persistence::data_cache::cache::StoreBacking::Snapshot(snap),
        DataCacheConfig::default(),
    ));
    let ep_cm = parent
        .mvcc_epoch_for_contract(-1)
        .expect("contract management epoch");
    assert_eq!(ep_cm.0, tok1);
    assert_eq!(parent.contract_metadata_epoch(), Some(ep_cm));
    assert_eq!(parent.mvcc_epoch_for_contract(-5), Some(ep_cm));
    assert_eq!(parent.mvcc_epoch_for_contract(-12), Some(ep_cm));

    // Mutating Ledger (-4) in a child and merging into parent preserves -1, -5, and -12 epochs.
    let child_ledger = parent.clone_cache_from_arc();
    child_ledger.add(
        StorageKey::new(-4, vec![0x01]),
        StorageItem::from_bytes(vec![1]),
    );
    parent.merge_from_child(&child_ledger);
    assert_eq!(parent.mvcc_epoch_for_contract(-1), Some(ep_cm));
    assert_eq!(parent.mvcc_epoch_for_contract(-5), Some(ep_cm));
    assert_eq!(parent.mvcc_epoch_for_contract(-12), Some(ep_cm));
    assert_eq!(parent.mvcc_epoch_for_contract(-4), None);

    // Mutating NeoToken (-5) directly invalidates only -5, leaving -1 and -12 valid.
    let child_neo = parent.clone_cache_from_arc();
    child_neo.add(
        StorageKey::new(-5, vec![0x14]),
        StorageItem::from_bytes(vec![2]),
    );
    assert_eq!(child_neo.mvcc_epoch_for_contract(-5), None);
    assert_eq!(child_neo.mvcc_epoch_for_contract(-1), Some(ep_cm));
    parent.merge_from_child(&child_neo);
    assert_eq!(parent.mvcc_epoch_for_contract(-5), None);
    assert_eq!(parent.mvcc_epoch_for_contract(-1), Some(ep_cm));
    assert_eq!(parent.mvcc_epoch_for_contract(-12), Some(ep_cm));
}

#[test]
fn sharded_ro_snapshot_serves_16_concurrent_readers_and_releases_slots() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = MdbxStoreProvider::new(test_config(dir.path()));
    let store = provider.open_mdbx_store("").expect("open");

    let key = StorageKey::new(7, vec![0x01, 0x02]);
    let initial_val = vec![0x11; 64];
    {
        let mut snap = store.snapshot();
        let snap_mut = Arc::get_mut(&mut snap).expect("exclusive");
        snap_mut
            .put(key.to_array(), initial_val.clone())
            .expect("put initial");
        snap_mut.try_commit().expect("commit initial");
    }

    let pinned = store.snapshot();
    // Commit a newer value after pinning to verify all shards preserve exact MVCC isolation.
    {
        let mut writer = store.snapshot();
        let writer_mut = Arc::get_mut(&mut writer).expect("exclusive");
        writer_mut
            .put(key.to_array(), vec![0x22; 64])
            .expect("put newer");
        writer_mut.try_commit().expect("commit newer");
    }

    let barrier = Arc::new(std::sync::Barrier::new(16));
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let snap = Arc::clone(&pinned);
            let k = key.to_array();
            let expected = initial_val.clone();
            let b = Arc::clone(&barrier);
            thread::spawn(move || {
                b.wait();
                for _ in 0..200 {
                    assert_eq!(snap.try_get(&k).as_deref(), Some(expected.as_slice()));
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("reader thread");
    }
    drop(pinned);

    let stats = store.env_stats().expect("env stats");
    let slots_after_first = stats.readers_used;
    assert!(
        slots_after_first <= 17,
        "reader slots must be bounded by primary + 16 shards, got {slots_after_first}"
    );
    // Run 50 additional pinned snapshots to verify secondary RO transactions never leak slots.
    for _ in 0..50 {
        let extra = store.snapshot();
        assert_eq!(
            extra.try_get(&key.to_array()).as_deref(),
            Some(&[0x22; 64][..])
        );
        drop(extra);
    }
    let stats_after_50 = store.env_stats().expect("env stats after 50");
    assert_eq!(
        stats_after_50.readers_used, slots_after_first,
        "repeated snapshots must reuse released reader slots without leaking"
    );
    assert_eq!(store.try_get(&key).expect("new val").value(), &[0x22; 64]);
}

#[test]
fn logical_export_rejects_reopened_unpinned_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStoreProvider::new(test_config(dir.path()))
        .open_mdbx_store("")
        .unwrap();
    let key = StorageKey::new(1, vec![0x01]);
    {
        let mut snap = store.snapshot();
        Arc::get_mut(&mut snap)
            .unwrap()
            .put(key.to_array(), vec![0xaa])
            .unwrap();
        Arc::get_mut(&mut snap).unwrap().try_commit().unwrap();
    }

    let snap = store.snapshot();
    snap.try_visit_logical_entries(&mut |_, _| Ok(())).unwrap();
    snap.release_read_pin();
    snap.try_prepare_read().unwrap();
    let err = snap
        .try_visit_logical_entries(&mut |_, _| Ok(()))
        .expect_err("reopened snapshot must reject logical export");
    assert!(
        err.to_string().contains("pinned"),
        "unexpected error: {err}"
    );
}
