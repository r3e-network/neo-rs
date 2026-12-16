use super::*;
use crate::persistence::{
    providers::MemoryStore,
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    seek_direction::SeekDirection,
    storage::StorageConfig,
    store::Store,
    store_provider::StoreProvider,
};
use crate::types::{StorageItem, StorageKey};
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
    //    - Tiny empty-like block (128B < 512B default) stays inline in MDBX,
    //    - Full block (>= 512B) offloads to StaticFileStore.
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
    assert_eq!(stats.inline_entries_written, 2);
    assert_eq!(stats.cold_entries_written, 2);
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
    let ckpt_target = ckpt_dir.path().join("backup");
    let ckpts = provider
        .checkpoint_all(&ckpt_target)
        .expect("checkpoint_all");
    assert_eq!(ckpts.len(), 1);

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
