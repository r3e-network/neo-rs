use super::*;
use std::sync::atomic::{AtomicU64, AtomicUsize};

fn item(value: &[u8]) -> StorageItem {
    StorageItem::from_bytes(value.to_vec())
}

fn state_of(cache: &PersistenceDataCache, key: &StorageKey) -> Option<TrackState> {
    cache
        .shared
        .inner
        .read()
        .dictionary
        .get(key)
        .map(|entry| entry.state)
}

fn untracked_read_config() -> DataCacheConfig {
    DataCacheConfig {
        track_reads_in_write_cache: false,
        ..DataCacheConfig::default()
    }
}

#[test]
fn delete_update_delete_preserves_the_tombstone() {
    let cache = PersistenceDataCache::new(false);
    let key = StorageKey::new(1, b"k".to_vec());

    cache.add(key.clone(), item(b"v1"));
    cache.commit();
    cache.delete(&key);
    assert_eq!(state_of(&cache, &key), Some(TrackState::Deleted));

    // Re-populating a tombstone modifies pre-existing data, so the entry
    // must remain tracked as a modification rather than a fresh add.
    cache.update(key.clone(), item(b"v2"));
    assert_eq!(state_of(&cache, &key), Some(TrackState::Changed));

    // The second delete must leave a real tombstone behind instead of
    // cancelling the entry (which would resurrect the old value on commit).
    cache.delete(&key);
    assert_eq!(state_of(&cache, &key), Some(TrackState::Deleted));
    assert_eq!(
        cache.extract_raw_changes(),
        vec![(key.to_array(), None)],
        "a re-deleted key must still emit a deletion"
    );

    let ledger_key = StorageKey::new(-4, vec![0x01, 0x02]);
    cache.add(ledger_key, item(b"ledger-block-payload"));
    let filtered = cache.extract_raw_changes_excluding_contract(-4);
    assert_eq!(filtered, vec![(key.to_array(), None)]);
}

#[test]
fn isolated_fork_does_not_share_the_parent_overlay() {
    let key = StorageKey::new(1, b"shared".to_vec());
    let store_get: Arc<StoreGetFn> =
        Arc::new(|_key: &StorageKey| Some(StorageItem::from_bytes(b"parent".to_vec())));
    let parent = PersistenceDataCache::new_with_config(
        false,
        Some(store_get),
        None,
        untracked_read_config(),
    );
    assert_eq!(parent.get(&key).unwrap().to_value(), b"parent".to_vec());

    let fork = parent.fork_isolated();
    fork.update(key.clone(), item(b"fork"));

    assert_eq!(fork.get(&key).unwrap().to_value(), b"fork".to_vec());
    // A speculative fork write must never become visible to the parent.
    assert_eq!(parent.get(&key).unwrap().to_value(), b"parent".to_vec());
}

#[test]
fn isolated_fork_of_cloned_overlay_reads_parent_without_committing_to_it() {
    let key = StorageKey::new(1, b"overlay-shared".to_vec());
    let store_get: Arc<StoreGetFn> =
        Arc::new(|_key: &StorageKey| Some(StorageItem::from_bytes(b"base".to_vec())));
    let parent = Arc::new(PersistenceDataCache::new_with_config(
        false,
        Some(store_get),
        None,
        untracked_read_config(),
    ));
    let overlay = parent.clone_cache_from_arc();
    let fork = overlay.fork_isolated();

    assert_eq!(fork.get(&key).unwrap().to_value(), b"base".to_vec());

    fork.update(key.clone(), item(b"fork-only"));
    fork.commit();

    assert_eq!(fork.get(&key).unwrap().to_value(), b"fork-only".to_vec());
    assert_eq!(overlay.get(&key).unwrap().to_value(), b"base".to_vec());
    assert_eq!(parent.get(&key).unwrap().to_value(), b"base".to_vec());
}

#[test]
fn late_reads_cannot_repopulate_a_refreshed_write_dictionary() {
    use std::sync::Barrier;
    let mut stale = Vec::new();
    for hot in [false, true] {
        for read in ["get", "get_tracked", "prewarm_hit", "prewarm_miss"] {
            let epoch = Arc::new(AtomicU64::new(0));
            let paused = Arc::new(Barrier::new(2));
            let key = StorageKey::new(9, b"account".to_vec());
            let pending = StorageKey::new(9, b"pending".to_vec());
            let get: Arc<StoreGetFn> = {
                let paused = Arc::clone(&paused);
                let epoch = Arc::clone(&epoch);
                Arc::new(move |_| {
                    if epoch.load(Ordering::Acquire) == 0 {
                        paused.wait();
                        paused.wait();
                        return (read != "prewarm_miss").then(|| item(b"old"));
                    }
                    Some(item(b"new"))
                })
            };
            let mut cache = PersistenceDataCache::new_with_config(
                false,
                Some(get),
                None,
                DataCacheConfig {
                    enable_hot_key_cache: hot,
                    ..Default::default()
                },
            );
            let generation = Arc::clone(&epoch);
            cache.set_generation_source(move || generation.load(Ordering::Acquire));
            std::thread::scope(|scope| {
                let reader = cache.clone();
                let target = &key;
                scope.spawn(move || match read {
                    "get" => {
                        reader.get(target);
                    }
                    "get_tracked" => {
                        reader.get_tracked(target);
                    }
                    _ => reader.prewarm_keys(std::slice::from_ref(target)),
                });
                paused.wait();
                // The other reader advances the shared dictionary while the
                // first still owns a result from the previous generation.
                epoch.store(1, Ordering::Release);
                cache.refresh_if_store_changed();
                cache.try_add(pending.clone(), item(b"local")).unwrap();
                paused.wait();
            });
            if cache.get(&key).map(|v| v.to_value()) != Some(b"new".to_vec()) {
                stale.push((hot, read));
            }
            assert_eq!(cache.get(&pending).unwrap().to_value(), b"local");
        }
    }
    assert!(stale.is_empty(), "stale results: {stale:?}");
}

#[test]
fn external_commit_generation_drops_stale_reads() {
    let backing = Arc::new(parking_lot::Mutex::new(b"v1".to_vec()));
    let backing_get = Arc::clone(&backing);
    let store_get: Arc<StoreGetFn> = Arc::new(move |_key: &StorageKey| {
        Some(StorageItem::from_bytes(backing_get.lock().clone()))
    });
    let mut cache = PersistenceDataCache::new_with_config(
        false,
        Some(store_get),
        None,
        DataCacheConfig::default(),
    );
    let generation = Arc::new(AtomicU64::new(0));
    let generation_probe = Arc::clone(&generation);
    cache.set_generation_source(move || generation_probe.load(Ordering::Acquire));

    let key = StorageKey::new(9, b"k".to_vec());
    let pending = StorageKey::new(9, b"pending".to_vec());
    assert_eq!(cache.get_tracked(&key).unwrap().to_value(), b"v1".to_vec());
    assert!(cache.contains_cached(&key));
    cache.try_add(pending.clone(), item(b"pending")).unwrap();

    // A sibling writer commits a new value and advances the store version.
    *backing.lock() = b"v2".to_vec();
    generation.fetch_add(1, Ordering::AcqRel);

    assert!(!cache.contains_cached(&key));
    assert_eq!(cache.get(&key).unwrap().to_value(), b"v2".to_vec());
    // Pending writes are owned by this cache and survive the refresh.
    assert_eq!(cache.get(&pending).unwrap().to_value(), b"pending".to_vec());
    assert_eq!(cache.pending_change_count(), 1);
}

fn find_keys(
    cache: &PersistenceDataCache,
    prefix: Option<&StorageKey>,
    direction: SeekDirection,
    skip: usize,
) -> Vec<Vec<u8>> {
    cache
        .find_with_skip(prefix, direction, skip)
        .map(|(key, _)| key.key().to_vec())
        .collect()
}

#[test]
fn find_with_skip_matches_csharp_seek_semantics() {
    let backing: Vec<(StorageKey, StorageItem)> = (0u8..5)
        .map(|i| (StorageKey::new(7, vec![0x01, i]), item(&[i])))
        .collect();
    let store_find: Arc<StoreFindFn> = Arc::new(
        move |prefix: Option<&StorageKey>, direction: SeekDirection| {
            let prefix_bytes = prefix.map(StorageKey::to_array);
            let mut entries: Vec<_> = backing
                .iter()
                .filter(|(key, _)| {
                    prefix_bytes
                        .as_ref()
                        .is_none_or(|prefix| key.as_bytes().starts_with(prefix))
                })
                .cloned()
                .collect();
            if direction == SeekDirection::Backward {
                entries.reverse();
            }
            entries
        },
    );
    let store_get: Arc<StoreGetFn> = Arc::new(|key: &StorageKey| {
        (key.key() == &[0x01u8, 0x01][..]).then(|| StorageItem::from_bytes(b"b1".to_vec()))
    });
    let cache = PersistenceDataCache::new_with_config(
        false,
        Some(store_get),
        Some(store_find),
        untracked_read_config(),
    );

    assert_eq!(
        find_keys(&cache, None, SeekDirection::Forward, 2),
        [vec![0x01, 0x02], vec![0x01, 0x03], vec![0x01, 0x04]]
    );
    assert_eq!(
        find_keys(&cache, None, SeekDirection::Forward, 5),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        find_keys(&cache, None, SeekDirection::Backward, 1),
        [
            vec![0x01, 0x03],
            vec![0x01, 0x02],
            vec![0x01, 0x01],
            vec![0x01, 0x00]
        ]
    );

    // Overlays participate in the skip window: a tombstone removes a
    // backing entry and a fresh add extends the tail.
    cache.add(StorageKey::new(7, vec![0x01, 0x05]), item(b"add5"));
    cache.delete(&StorageKey::new(7, vec![0x01, 0x01]));
    assert_eq!(
        find_keys(&cache, None, SeekDirection::Forward, 1),
        [
            vec![0x01, 0x02],
            vec![0x01, 0x03],
            vec![0x01, 0x04],
            vec![0x01, 0x05]
        ]
    );
}

#[test]
fn unprefixed_find_uses_serialized_byte_order() {
    // A real provider returns unprefixed scans in byte order; the overlay
    // forces the merged path where the BTreeMap would otherwise reorder
    // numerically. C# StorageKeyComparer orders 0x07 < 0x0A < 0xFB, i.e.
    // id 7, then id 10, then id -5.
    let negative = StorageKey::new(-5, vec![0x01]);
    let positive = StorageKey::new(10, vec![0x02]);
    let store_find: Arc<StoreFindFn> = Arc::new(
        move |prefix: Option<&StorageKey>, direction: SeekDirection| {
            let prefix_bytes = prefix.map(StorageKey::to_array);
            let mut entries: Vec<_> = [
                (positive.clone(), item(b"p")),
                (negative.clone(), item(b"n")),
            ]
            .into_iter()
            .filter(|(key, _)| {
                prefix_bytes
                    .as_ref()
                    .is_none_or(|prefix| key.as_bytes().starts_with(prefix))
            })
            .collect();
            if direction == SeekDirection::Backward {
                entries.reverse();
            }
            entries
        },
    );
    let store_get: Arc<StoreGetFn> = Arc::new(|_key: &StorageKey| None);
    let cache = PersistenceDataCache::new_with_config(
        false,
        Some(store_get),
        Some(store_find),
        untracked_read_config(),
    );

    cache.add(StorageKey::new(7, vec![0x03]), item(b"overlay"));

    let ids: Vec<i32> = cache
        .find(None, SeekDirection::Forward)
        .map(|(key, _)| key.id())
        .collect();
    assert_eq!(ids, [7, 10, -5], "byte order puts id 7, 10 before id -5");

    let ids: Vec<i32> = cache
        .find(None, SeekDirection::Backward)
        .map(|(key, _)| key.id())
        .collect();
    assert_eq!(ids, [-5, 10, 7]);
}

#[test]
fn cache_only_unprefixed_find_uses_serialized_byte_order() {
    let cache = PersistenceDataCache::new(false);
    cache.add(StorageKey::new(-5, vec![0x01]), item(b"n"));
    cache.add(StorageKey::new(10, vec![0x02]), item(b"p"));

    let ids: Vec<i32> = cache
        .find(None, SeekDirection::Forward)
        .map(|(key, _)| key.id())
        .collect();
    assert_eq!(ids, [10, -5]);
}

#[test]
fn try_update_batch_uncached_invalidates_hot_key_cache_and_fires_hooks() {
    let added_key = StorageKey::new(1, b"added".to_vec());
    let backed_key = StorageKey::new(1, b"backed".to_vec());
    let untouched_key = StorageKey::new(1, b"untouched".to_vec());
    let backed_clone = backed_key.clone();
    let untouched_clone = untouched_key.clone();
    let store_get: Arc<StoreGetFn> = Arc::new(move |key: &StorageKey| {
        if *key == backed_clone {
            Some(item(b"old-backed"))
        } else if *key == untouched_clone {
            Some(item(b"stay"))
        } else {
            None
        }
    });

    let config = DataCacheConfig {
        track_reads_in_write_cache: false,
        enable_hot_key_cache: true,
        ..DataCacheConfig::default()
    };
    let cache = PersistenceDataCache::new_with_config(false, Some(store_get), None, config);

    // Warm hot_key_cache for backed_key and untouched_key.
    assert_eq!(cache.get(&backed_key).unwrap().to_value(), b"old-backed");
    assert_eq!(cache.get(&untouched_key).unwrap().to_value(), b"stay");

    cache.try_add(added_key.clone(), item(b"initial")).unwrap();
    let read_events = Arc::new(AtomicUsize::new(0));
    let update_events = Arc::new(AtomicUsize::new(0));
    let r_counter = Arc::clone(&read_events);
    let u_counter = Arc::clone(&update_events);
    cache.on_read(Arc::new(move |_, _, _| {
        r_counter.fetch_add(1, Ordering::Relaxed);
    }));
    cache.on_update(Arc::new(move |_, _, _| {
        u_counter.fetch_add(1, Ordering::Relaxed);
    }));

    cache
        .try_update_batch_uncached(vec![
            (added_key.clone(), item(b"updated-add")),
            (backed_key.clone(), item(b"updated-backed")),
        ])
        .unwrap();

    // Preserves Added -> Added vs NotFound -> Changed semantics.
    assert_eq!(state_of(&cache, &added_key), Some(TrackState::Added));
    assert_eq!(state_of(&cache, &backed_key), Some(TrackState::Changed));
    assert_eq!(cache.get(&added_key).unwrap().to_value(), b"updated-add");
    assert_eq!(
        cache.get(&backed_key).unwrap().to_value(),
        b"updated-backed"
    );
    // Registered hooks still fire.
    assert_eq!(update_events.load(Ordering::Relaxed), 2);
    assert_eq!(cache.get(&untouched_key).unwrap().to_value(), b"stay");
    assert_eq!(read_events.load(Ordering::Relaxed), 1);
}

#[test]
fn single_lock_delete_and_cache_fast_paths_preserve_state_transitions() {
    let k_added = StorageKey::new(2, b"a".to_vec());
    let k_none = StorageKey::new(2, b"n".to_vec());
    let k_backed = StorageKey::new(2, b"b".to_vec());
    let k_missing = StorageKey::new(2, b"m".to_vec());
    let k_backed_clone = k_backed.clone();
    let store_get: Arc<StoreGetFn> =
        Arc::new(move |key: &StorageKey| (*key == k_backed_clone).then(|| item(b"in-store")));
    let cache = PersistenceDataCache::new_with_config(
        false,
        Some(store_get),
        None,
        DataCacheConfig::default(),
    );

    // Hot-key cache empty fast-path before any fills.
    assert!(cache.get(&k_missing).is_none());
    cache.delete(&k_missing);
    assert_eq!(state_of(&cache, &k_missing), None);

    // Added -> delete removes entry completely.
    cache.try_add(k_added.clone(), item(b"v")).unwrap();
    cache.try_delete(&k_added).unwrap();
    assert_eq!(state_of(&cache, &k_added), None);

    // TrackState::None -> delete becomes Deleted.
    cache.try_add(k_none.clone(), item(b"v2")).unwrap();
    cache.commit();
    assert_eq!(state_of(&cache, &k_none), Some(TrackState::None));
    cache.try_delete(&k_none).unwrap();
    assert_eq!(state_of(&cache, &k_none), Some(TrackState::Deleted));
    cache.try_delete(&k_none).unwrap();
    assert_eq!(state_of(&cache, &k_none), Some(TrackState::Deleted));

    // NotFound in dictionary + present in backing store -> Deleted.
    cache.try_delete(&k_backed).unwrap();
    assert_eq!(state_of(&cache, &k_backed), Some(TrackState::Deleted));
}

#[test]
fn find_linear_merge_and_single_lock_batch_merge_match_canonical_semantics() {
    let k1 = StorageKey::new(5, vec![0x01]);
    let k2 = StorageKey::new(5, vec![0x02]);
    let k3 = StorageKey::new(5, vec![0x03]);
    let k4 = StorageKey::new(-2, vec![0x04]);

    let backed = vec![
        (k1.clone(), item(b"base-1")),
        (k2.clone(), item(b"base-2")),
        (k3.clone(), item(b"base-3")),
    ];
    let store_get: Arc<StoreGetFn> = {
        let backed = backed.clone();
        Arc::new(move |key: &StorageKey| {
            backed
                .iter()
                .find(|(candidate, _)| candidate == key)
                .map(|(_, value)| value.clone())
        })
    };
    let store_find: Arc<StoreFindFn> = Arc::new(move |prefix, direction| {
        let prefix_bytes = prefix.map(|p| p.as_bytes().into_owned());
        let mut rows: Vec<(StorageKey, StorageItem)> = backed
            .iter()
            .filter(|(k, _)| {
                prefix_bytes
                    .as_deref()
                    .is_none_or(|p| k.starts_with_serialized(p))
            })
            .cloned()
            .collect();
        match direction {
            SeekDirection::Forward => rows.sort_by(|(a, _), (b, _)| a.compare_serialized(b)),
            SeekDirection::Backward => rows.sort_by(|(a, _), (b, _)| b.compare_serialized(a)),
        }
        rows
    });

    let parent = PersistenceDataCache::new_with_config(
        false,
        Some(store_get),
        Some(store_find),
        DataCacheConfig::default(),
    );
    let child = parent.clone_cache();
    child.try_update(k2.clone(), item(b"override-2")).unwrap();
    child.try_delete(&k1).unwrap();
    child.try_add(k4.clone(), item(b"added-neg")).unwrap();

    // Forward & backward linear-merged scans (with prefix and without prefix)
    let prefix_5 = StorageKey::new(5, Vec::new());
    let fwd: Vec<_> = child
        .find(Some(&prefix_5), SeekDirection::Forward)
        .map(|(k, v)| (k, v.to_value()))
        .collect();
    assert_eq!(
        fwd,
        vec![
            (k2.clone(), b"override-2".to_vec()),
            (k3.clone(), b"base-3".to_vec()),
        ]
    );
    let bwd: Vec<_> = child
        .find(Some(&prefix_5), SeekDirection::Backward)
        .map(|(k, v)| (k, v.to_value()))
        .collect();
    assert_eq!(
        bwd,
        vec![
            (k3.clone(), b"base-3".to_vec()),
            (k2.clone(), b"override-2".to_vec()),
        ]
    );

    // Unprefixed scan orders positive id (5) before negative id (-2 = 0xFEFFFFFF).
    let unprefixed: Vec<_> = child
        .find(None, SeekDirection::Forward)
        .map(|(k, _)| k.id)
        .collect();
    assert_eq!(unprefixed, vec![5, 5, -2]);

    // Single-lock merge_from_child applies Added, Changed, Deleted into parent.
    parent.merge_from_child(&child);
    assert!(parent.get(&k1).is_none());
    assert_eq!(parent.get(&k2).unwrap().to_value(), b"override-2");
    assert_eq!(parent.get(&k3).unwrap().to_value(), b"base-3");
    assert_eq!(parent.get(&k4).unwrap().to_value(), b"added-neg");
    assert!(child.tracked_items().is_empty());
}

#[test]
fn seek_limited_paginates_past_tombstones_for_store_seek_and_store_find() {
    use crate::persistence::ReadOnlyStore;
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::write_store::WriteStore;

    let mut store = MemoryStore::new();
    let k1 = StorageKey::new(9, vec![0x01]);
    let k2 = StorageKey::new(9, vec![0x02]);
    let k3 = StorageKey::new(9, vec![0x03]);
    let k4 = StorageKey::new(9, vec![0x04]);
    for (k, v) in [(&k1, b"v1"), (&k2, b"v2"), (&k3, b"v3"), (&k4, b"v4")] {
        store.put(k.to_array(), v.to_vec()).unwrap();
    }

    // 1. store_seek path: delete the first 2 keys and ask for limit=2.
    let mut seek_cache = PersistenceDataCache::new_with_config(
        false,
        {
            let store = store.clone();
            Some(Arc::new(move |key| {
                store.try_get(&key.to_array()).map(StorageItem::from_bytes)
            }))
        },
        None,
        DataCacheConfig::default(),
    );
    seek_cache.set_store_seek(move |prefix, start, direction, limit| {
        store.seek_limited(prefix, start, direction, limit)
    });
    seek_cache.delete(&k1);
    seek_cache.delete(&k2);

    let prefix = StorageKey::new(9, Vec::new());
    let fwd_seek: Vec<_> = seek_cache
        .seek_limited(Some(&prefix), None, SeekDirection::Forward, 2)
        .into_iter()
        .map(|(k, v)| (k, v.to_value()))
        .collect();
    assert_eq!(
        fwd_seek,
        vec![(k3.clone(), b"v3".to_vec()), (k4.clone(), b"v4".to_vec())]
    );

    // 2. store_find fallback path: delete first 2 keys and ask for limit=2.
    let backed = vec![
        (k1.clone(), item(b"v1")),
        (k2.clone(), item(b"v2")),
        (k3.clone(), item(b"v3")),
        (k4.clone(), item(b"v4")),
    ];
    let find_cache = PersistenceDataCache::new_with_config(
        false,
        Some({
            let backed = backed.clone();
            Arc::new(move |key| {
                backed
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
            })
        }),
        Some(Arc::new(move |prefix_arg, direction| {
            let p = prefix_arg.map(|k| k.as_bytes().into_owned());
            let mut rows: Vec<_> = backed
                .iter()
                .filter(|(k, _)| p.as_deref().is_none_or(|pb| k.starts_with_serialized(pb)))
                .cloned()
                .collect();
            if matches!(direction, SeekDirection::Backward) {
                rows.reverse();
            }
            rows
        })),
        DataCacheConfig::default(),
    );
    find_cache.delete(&k1);
    find_cache.delete(&k2);

    let fwd_find: Vec<_> = find_cache
        .seek_limited(Some(&prefix), None, SeekDirection::Forward, 2)
        .into_iter()
        .map(|(k, v)| (k, v.to_value()))
        .collect();
    assert_eq!(fwd_find, vec![(k3, b"v3".to_vec()), (k4, b"v4".to_vec())]);
}

#[test]
fn pinned_contract_view_excludes_only_writes_to_the_requested_contract() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    let mut store = MemoryStore::new();
    let key = StorageKey::create(-7, 1);
    store.put(key.to_array(), vec![1]).unwrap();
    let snapshot = store.snapshot();
    let view = snapshot.pinned_rpc_view().unwrap();
    store.put(key.to_array(), vec![2]).unwrap();
    let parent = StoreCache::new_from_snapshot(snapshot).data_cache_arc();
    let child = parent.clone_cache_from_arc();
    assert_eq!(child.pinned_view_for_contract(-7), Some(view));
    assert_ne!(store.snapshot().pinned_rpc_view(), Some(view));
    assert_eq!(child.mvcc_epoch_for_contract(-7), None);
    child.add(StorageKey::create(-4, 2), item(&[3]));
    assert_eq!(child.pinned_view_for_contract(-7), Some(view));
    assert_eq!(child.pinned_view_for_contract(-4), None);
    parent.delete(&key);
    assert_eq!(child.pinned_view_for_contract(-7), None);
    assert_eq!(child.pinned_view_for_contract(-1), Some(view));
    let live = StoreCache::new_from_store(Arc::new(store), false);
    assert_eq!(live.data_cache().pinned_view_for_contract(-7), None);
}

fn check_detached_pinned_read(store: &dyn Store) {
    use crate::persistence::StoreCache;

    let key = StorageKey::create(-7, 1);
    let write = |value| {
        let mut writer = StoreCache::new_from_snapshot(store.snapshot());
        writer.update(key.clone(), item(&[value]));
        writer.try_commit().unwrap();
    };
    write(1);
    let source = StoreCache::new_from_snapshot(store.snapshot());
    let root = source.data_cache();
    let view = root.immutable_backing_view().unwrap();
    let generation = root.store_generation();
    write(2);
    let detached = root.detached_pinned_read().unwrap();
    assert!(Arc::ptr_eq(
        root.backing_snapshot().unwrap(),
        detached.backing_snapshot().unwrap()
    ));
    assert!(!Arc::ptr_eq(&root.shared, &detached.shared));
    assert_eq!(detached.store_generation(), generation);
    assert!(detached.is_read_only());
    assert!(!detached.config.track_reads_in_write_cache);
    assert!(detached.hot_key_cache.is_none());
    assert_eq!(
        detached.try_update(key.clone(), item(&[9])),
        Err(DataCacheError::ReadOnly)
    );
    assert_eq!(detached.commit_and_drain(), Err(DataCacheError::ReadOnly));

    // Delay the first read until the source (including its local edit) is
    // gone and the backing store has advanced again. No sleeps or live reads.
    let (resume, wait) = std::sync::mpsc::channel();
    let worker_key = key.clone();
    let worker = std::thread::spawn(move || {
        wait.recv().unwrap();
        assert_eq!(detached.immutable_backing_view(), Some(view));
        assert_eq!(detached.get(&worker_key), Some(item(&[1])));
        assert_eq!(state_of(&detached, &worker_key), None);
    });
    root.update(key.clone(), item(&[8]));
    assert!(root.detached_pinned_read().is_none());
    drop(source);
    write(3);
    write(4);
    let latest = store.snapshot();
    assert_ne!(latest.pinned_rpc_view(), Some(view));
    assert_eq!(latest.try_get_bytes(&key.to_array()), Some(vec![4]));
    resume.send(()).unwrap();
    worker.join().unwrap();

    latest.release_read_pin();
    let released = StoreCache::new_from_snapshot(latest);
    assert!(released.data_cache().detached_pinned_read().is_none());
}

#[test]
fn memory_detached_pinned_read_outlives_source() {
    use crate::persistence::providers::MemoryStore;
    check_detached_pinned_read(&MemoryStore::new());
}

#[test]
#[cfg(feature = "mdbx")]
fn mdbx_detached_pinned_read_outlives_source() {
    use crate::persistence::providers::{MdbxConfig, MdbxStoreProvider};

    let dir = tempfile::tempdir().unwrap();
    let mut config = MdbxConfig::default().with_max_map_size(128 * 1024 * 1024);
    config.storage.path = dir.path().to_path_buf();
    let store = MdbxStoreProvider::new(config).open_mdbx_store("").unwrap();
    check_detached_pinned_read(store.as_ref());
}

#[test]
fn detached_pinned_read_rejects_live_observed_and_overlay_views() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    struct Observer;
    impl StorageAccessObserver for Observer {
        fn on_read(&self, _: &StorageKey, _: bool) {}
        fn on_find(&self, _: Option<&StorageKey>, _: &[StorageKey]) {}
        fn on_write(&self, _: &StorageKey) {}
    }

    let mut store = MemoryStore::new();
    let empty = StoreCache::new_from_snapshot(store.snapshot());
    assert!(empty.data_cache().detached_pinned_read().is_none());
    let key = StorageKey::create(-7, 1);
    store.put(key.to_array(), vec![1]).unwrap();
    let current = StoreCache::new_from_snapshot(store.snapshot());
    let root = current.data_cache();
    assert!(root.detached_pinned_read().is_some());
    assert!(root.clone_cache().detached_pinned_read().is_none());
    assert!(root.fork_isolated().detached_pinned_read().is_none());
    let mut dynamic = root.clone();
    dynamic.set_generation_source(|| 1);
    assert!(dynamic.detached_pinned_read().is_none());
    let hooked = root.clone();
    hooked.on_read(Arc::new(|_, _, _| {}));
    assert!(hooked.detached_pinned_read().is_none());
    let hooked = root.clone();
    hooked.on_update(Arc::new(|_, _, _| {}));
    assert!(hooked.detached_pinned_read().is_none());
    root.set_access_observer(Some(Arc::new(Observer)));
    assert!(root.detached_pinned_read().is_none());
    root.set_access_observer(None);
    root.set_state_reads_collector(Some(Arc::new(BlockStateReadsCollector::new())));
    assert!(root.detached_pinned_read().is_none());
    root.set_state_reads_collector(None);
    assert!(root.detached_pinned_read().is_some());
    root.delete(&key);
    assert!(root.detached_pinned_read().is_none());
    let live = StoreCache::new_from_store(Arc::new(store), true);
    assert!(live.data_cache().detached_pinned_read().is_none());
}

fn check_committed_mirrors_do_not_alias_pinned_views(store: &dyn Store) {
    use crate::persistence::StoreCache;

    let key = StorageKey::create(-7, 1);
    let mut seed = StoreCache::new_from_snapshot(store.snapshot());
    seed.update(key.clone(), item(&[1]));
    seed.try_commit().unwrap();

    let snapshot = store.snapshot();
    let view = snapshot.pinned_rpc_view().unwrap();
    let mut writer = StoreCache::new_from_snapshot(Arc::clone(&snapshot));
    let survivor = writer.data_cache().clone();
    let child = survivor.clone_cache();
    child.update(key.clone(), item(&[2]));
    child.commit_and_drain().unwrap();
    assert!(survivor.has_pending_contract_writes(-7));
    writer.try_commit().unwrap();
    assert_eq!(snapshot.try_get_bytes(&key.to_array()), Some(vec![1]));
    assert_eq!(
        store.snapshot().try_get_bytes(&key.to_array()),
        Some(vec![2])
    );
    assert_eq!(snapshot.pinned_rpc_view(), Some(view));

    let fork = survivor.fork_isolated();
    for cache in [writer.data_cache(), &survivor, &child, &fork] {
        assert!(!cache.has_pending_changes());
        assert!(!cache.has_pending_contract_writes(-7));
        assert_eq!(cache.get(&key), Some(item(&[2])));
        assert_eq!(cache.pinned_view_for_contract(-7), None);
        assert_eq!(cache.mvcc_epoch_for_contract(-7), None);
        assert_eq!(cache.mvcc_epoch(), None);
        assert!(cache.detached_pinned_read().is_none());
        assert_eq!(cache.pinned_view_for_contract(-1), Some(view));
        let expected = vec![(key.clone(), item(&[2]))];
        for direction in [SeekDirection::Forward, SeekDirection::Backward] {
            assert_eq!(
                cache.find(Some(&key), direction).collect::<Vec<_>>(),
                expected
            );
            assert_eq!(cache.seek_limited(Some(&key), None, direction, 1), expected);
        }
    }

    // Returning to the old pin is valid only after the overlay has been discarded.
    survivor.reset();
    assert_eq!(child.get(&key), Some(item(&[1])));
    assert_eq!(child.pinned_view_for_contract(-7), Some(view));
    assert_eq!(fork.get(&key), Some(item(&[2])));
    assert_eq!(fork.pinned_view_for_contract(-7), None);
}

#[test]
fn memory_committed_mirrors_do_not_alias_pinned_views() {
    use crate::persistence::providers::MemoryStore;
    check_committed_mirrors_do_not_alias_pinned_views(&MemoryStore::new());
}

#[test]
fn test_snapshot_cache_delete_no_resurrect() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;
    let store = MemoryStore::new();
    let key = StorageKey::new(-7, vec![0x42]);
    let mut seed = StoreCache::new_from_snapshot(store.snapshot());
    seed.update(key.clone(), item(&[1]));
    seed.try_commit().unwrap();

    let mut writer = StoreCache::new_from_snapshot(store.snapshot());
    let cache = writer.data_cache().clone();
    assert_eq!(cache.get(&key), Some(item(&[1])));
    cache.delete(&key);
    writer.try_commit().unwrap();

    // Underlying snapshot still has [1]; cache mirror must keep tombstone.
    assert_eq!(cache.get(&key), None);
    assert!(
        cache
            .find(Some(&key), SeekDirection::Forward)
            .next()
            .is_none()
    );
    assert!(
        cache
            .seek_limited(Some(&key), None, SeekDirection::Forward, 1)
            .is_empty()
    );
    let child = cache.clone_cache();
    assert_eq!(child.get(&key), None);
}

#[test]
#[cfg(feature = "mdbx")]
fn mdbx_committed_mirrors_do_not_alias_pinned_views() {
    use crate::persistence::providers::{MdbxConfig, MdbxStoreProvider};

    let dir = tempfile::tempdir().unwrap();
    let mut config = MdbxConfig::default().with_max_map_size(128 * 1024 * 1024);
    config.storage.path = dir.path().to_path_buf();
    let store = MdbxStoreProvider::new(config).open_mdbx_store("").unwrap();
    check_committed_mirrors_do_not_alias_pinned_views(store.as_ref());
}

#[test]
fn retaining_parent_values_cannot_survive_rollback_as_clean_views() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    let key = StorageKey::create(-1, 1);
    let mut store = MemoryStore::new();
    store.put(key.to_array(), vec![1]).unwrap();
    let snapshot = store.snapshot();
    let view = snapshot.pinned_rpc_view().unwrap();
    let writer = StoreCache::new_from_snapshot(snapshot);
    let root = writer.data_cache();
    let child = root.clone_cache();
    let sibling = root.clone_cache();
    child.update(key.clone(), item(&[2]));
    child.commit();
    assert_eq!(sibling.get_tracked(&key), Some(item(&[2])));
    let fork = sibling.fork_isolated();
    root.reset();

    assert_eq!(root.pinned_view_for_contract(-1), Some(view));
    assert_eq!(root.memory_contract_metadata_id(), Some(view.0));
    for cache in [&child, &sibling, &fork] {
        assert_eq!(cache.get(&key), Some(item(&[2])));
        assert!(!cache.has_pending_changes());
        assert_eq!(cache.pinned_view_for_contract(-1), None);
        assert_eq!(cache.memory_contract_metadata_id(), None);
        assert_eq!(cache.pinned_view_for_contract(-7), Some(view));
        cache.reset();
        assert_eq!(cache.get_tracked(&key), Some(item(&[1])));
        assert_eq!(cache.pinned_view_for_contract(-1), Some(view));
        assert_eq!(cache.memory_contract_metadata_id(), Some(view.0));
    }
}

#[test]
fn pending_raw_rows_exclude_the_state_root_view_only() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    let mut store = MemoryStore::new();
    let key = StorageKey::create(i32::MIN, 4);
    store.put(key.to_array(), vec![1]).unwrap();
    let writer = StoreCache::new_from_snapshot(store.snapshot());
    let root = writer.data_cache();
    let view = root.pinned_view_for_contract(i32::MIN).unwrap();
    root.stage_commit_only_raw_writes(vec![(StorageKey::create(-4, 4).to_array(), vec![9])])
        .unwrap();
    assert_eq!(root.pinned_view_for_contract(i32::MIN), Some(view));
    root.stage_bulk_raw_slice(&key.to_array(), &[2]).unwrap();
    let child = root.clone_cache();
    for cache in [root, &child] {
        assert_eq!(cache.get(&key), Some(item(&[2])));
        assert!(cache.has_pending_contract_writes(i32::MIN));
        assert_eq!(cache.pinned_view_for_contract(i32::MIN), None);
        assert_eq!(cache.pinned_view_for_contract(-7), Some(view));
    }
}

#[test]
fn retained_raw_mirrors_after_commit_exclude_the_old_pin() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    for prewarm in [false, true] {
        let mut store = MemoryStore::new();
        let key = StorageKey::create(i32::MIN, 4);
        store.put(key.to_array(), vec![1]).unwrap();
        let mut writer = StoreCache::new_from_snapshot(store.snapshot());
        let root = writer.data_cache_arc();
        let view = root.pinned_view_for_contract(i32::MIN).unwrap();
        root.stage_bulk_raw_slice(&key.to_array(), &[2]).unwrap();
        if prewarm {
            root.prewarm_keys(std::slice::from_ref(&key));
        } else {
            assert_eq!(root.get_tracked(&key), Some(item(&[2])));
        }
        writer.try_commit().unwrap();
        assert!(!root.has_pending_changes());
        assert_eq!(root.get(&key), Some(item(&[2])));
        assert_eq!(
            root.pinned_view_for_contract(i32::MIN),
            None,
            "prewarm={prewarm}"
        );
        assert_eq!(root.pinned_view_for_contract(-7), Some(view));
        assert_eq!(
            root.seek_limited(Some(&key), None, SeekDirection::Forward, 1),
            vec![(key.clone(), item(&[2]))]
        );
        // A raw batch must fall back to the tracked value instead of reading
        // the old pin through the raw delegate.
        assert_eq!(
            root.try_multi_get_raw_uncached_for_state_root(&[&key.to_array()]),
            None
        );
    }
}

#[test]
fn pending_contract_writes_and_store_generation_delegate_to_parent_overlay() {
    let mut parent_cache = PersistenceDataCache::new(false);
    let gen_counter = Arc::new(std::sync::atomic::AtomicU64::new(77));
    {
        let gen_counter = Arc::clone(&gen_counter);
        parent_cache.set_generation_source(move || gen_counter.load(Ordering::Relaxed));
    }
    let parent = Arc::new(parent_cache);
    let child = Arc::new(parent.clone_cache_from_arc());
    let grandchild = child.clone_cache_from_arc();

    assert_eq!(child.store_generation(), 77);
    assert_eq!(grandchild.store_generation(), 77);
    assert!(!parent.has_pending_contract_writes(-7));
    assert!(!child.has_pending_contract_writes(-7));
    assert!(!grandchild.has_pending_contract_writes(-7));

    parent.add(StorageKey::new(-7, b"fee".to_vec()), item(b"val"));
    assert!(parent.has_pending_contract_writes(-7));
    assert!(child.has_pending_contract_writes(-7));
    assert!(grandchild.has_pending_contract_writes(-7));
    assert!(!child.has_pending_contract_writes(-5));

    let isolated = child.fork_isolated();
    assert!(isolated.has_pending_contract_writes(-7));
    assert_eq!(isolated.store_generation(), 77);

    parent.commit();
    assert!(!parent.has_pending_contract_writes(-7));
    assert!(!child.has_pending_contract_writes(-7));

    child.add(StorageKey::new(-7, b"fee2".to_vec()), item(b"val2"));
    assert!(child.has_pending_contract_writes(-7));
    assert!(grandchild.has_pending_contract_writes(-7));
    child.reset();
    assert!(!child.has_pending_contract_writes(-7));
    assert!(!grandchild.has_pending_contract_writes(-7));
}

#[test]
fn state_root_dict_prefix_mask_scopes_raw_bypass_and_commit_only_raw_writes_fall_back() {
    use std::sync::atomic::AtomicUsize;

    let calls = Arc::new(AtomicUsize::new(0));
    let mut cache = PersistenceDataCache::new(false);
    {
        let calls = Arc::clone(&calls);
        cache.set_store_multi_get_raw(move |keys| {
            calls.fetch_add(1, Ordering::Relaxed);
            keys.iter()
                .map(|raw| Some(vec![raw.last().copied().unwrap_or(0)]))
                .collect()
        });
    }

    let node_key = StorageKey::new(i32::MIN, vec![0xf1, 0x22]);
    let node_raw = node_key.to_array();
    // Staging prefix 0xf0 into `dictionary` must not block raw lookups for prefix 0xf1.
    cache.add(
        StorageKey::new(i32::MIN, vec![0xf0, 0, 0, 0, 1]),
        item(b"root1"),
    );
    assert_eq!(
        cache.try_multi_get_raw_uncached_for_state_root(&[node_raw.as_slice()]),
        Some(vec![Some(vec![0x22])])
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Staging prefix 0xf1 into `dictionary` blocks raw bypass for 0xf1 queries.
    cache.add(node_key, item(b"dict-node"));
    assert_eq!(
        cache.try_multi_get_raw_uncached_for_state_root(&[node_raw.as_slice()]),
        None
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Without a raw getter (`MemoryStore`-style cache), stage_commit_only_raw_writes falls back cleanly.
    let no_raw = PersistenceDataCache::new(false);
    let fallback_key = StorageKey::new(-4, vec![0x09, 0, 0, 0, 7]);
    no_raw
        .stage_commit_only_raw_writes(vec![(fallback_key.to_array(), b"block-hash".to_vec())])
        .unwrap();
    assert_eq!(no_raw.get(&fallback_key).unwrap().to_value(), b"block-hash");
}

#[test]
fn in_place_patch_updates_value_without_replacing_item_and_falls_back_when_unsafe() {
    let cache = PersistenceDataCache::new(false);
    let key = StorageKey::new(-5, b"record".to_vec());

    // Missing key: decline so the caller can fall back.
    assert!(!cache.try_patch_value_in_place(&key, |bytes| {
        bytes[0] = 0;
        true
    }));

    let mut payload = b"\x01\x00\x00\x00\x00\x00rest".to_vec();
    payload.resize(48, b'x');
    cache.add(key.clone(), item(&payload));
    assert_eq!(state_of(&cache, &key), Some(TrackState::Added));
    let raw_ptr = cache
        .shared
        .inner
        .read()
        .dictionary
        .get(&key)
        .map(|entry| entry.item.value().as_ptr());
    assert!(cache.try_patch_value_in_place(&key, |bytes| {
        bytes[5] = 0x41;
        true
    }));
    assert_eq!(state_of(&cache, &key), Some(TrackState::Added));
    let mut expected = payload.clone();
    expected[5] = 0x41;
    assert_eq!(cache.get(&key).unwrap().to_value(), expected);
    assert_eq!(
        raw_ptr,
        cache
            .shared
            .inner
            .read()
            .dictionary
            .get(&key)
            .map(|entry| entry.item.value().as_ptr()),
        "in-place patch must keep the original value allocation"
    );

    // A patch closure that declines must leave the value untouched.
    assert!(!cache.try_patch_value_in_place(&key, |_| false));
    assert_eq!(cache.get(&key).unwrap().to_value(), expected);

    // After commit the entry state is None; patching transitions it to Changed.
    cache.commit();
    assert_eq!(state_of(&cache, &key), Some(TrackState::None));
    assert!(cache.try_patch_value_in_place(&key, |bytes| {
        bytes[5] = 0x46;
        true
    }));
    assert_eq!(state_of(&cache, &key), Some(TrackState::Changed));

    // Shared value buffers (>32B), constant items, and read-only caches decline.
    let shared_key = StorageKey::new(-5, b"shared".to_vec());
    let mut shared_payload = b"\x01\x00\x00\x00\x00\x00shared".to_vec();
    shared_payload.resize(48, b's');
    let shared_value = item(&shared_payload);
    cache.add(shared_key.clone(), shared_value.clone());
    assert!(!cache.try_patch_value_in_place(&shared_key, |bytes| {
        bytes[5] = 0x41;
        true
    }));
    assert_eq!(shared_value.to_value(), shared_payload);
    drop(shared_value);
    assert!(cache.try_patch_value_in_place(&shared_key, |bytes| {
        bytes[5] = 0x41;
        true
    }));

    let constant_key = StorageKey::new(-5, b"const".to_vec());
    cache.add(constant_key.clone(), StorageItem::constant(b"c".to_vec()));
    assert!(!cache.try_patch_value_in_place(&constant_key, |bytes| {
        bytes[0] = b'C';
        true
    }));

    let read_only = PersistenceDataCache::new(true);
    read_only.add(key.clone(), item(b"ro"));
    assert!(!read_only.try_patch_value_in_place(&key, |bytes| {
        bytes[0] = b'R';
        true
    }));
}

#[test]
fn isolated_fork_commit_and_drain_is_isolated_and_child_preserves_bulk_raw_writes() {
    use std::collections::HashMap;

    let backing: Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>> = Arc::new(RwLock::new(HashMap::new()));
    let getter_map = Arc::clone(&backing);
    let multi_map = Arc::clone(&backing);
    let mut parent = PersistenceDataCache::new_with_store(
        false,
        Some(Arc::new(move |key| {
            getter_map
                .read()
                .get(&key.to_array())
                .cloned()
                .map(StorageItem::from_bytes)
        })),
        None,
    );
    parent.set_store_multi_get_raw(move |keys| {
        let guard = multi_map.read();
        keys.iter().map(|k| guard.get(*k).cloned()).collect()
    });

    let key = StorageKey::new(1, b"k".to_vec());
    let raw_key = StorageKey::new(i32::MIN, vec![0xAA, 0x01]).to_array();

    // Isolated fork must never mutate parent even on commit_and_drain().
    let fork = parent.fork_isolated();
    fork.add(key.clone(), item(b"fork-val"));
    fork.commit_and_drain().expect("fork drain");
    assert!(parent.try_get(&key).is_none());

    // Attached child preserves bulk_raw_writes across both commit_and_drain() and commit().
    let child_drain = parent.clone_cache();
    child_drain
        .stage_commit_only_raw_writes(vec![(raw_key.clone(), b"raw-1".to_vec())])
        .expect("stage drain raw");
    child_drain.commit_and_drain().expect("child drain");
    assert_eq!(parent.shared.inner.read().owned_raw_writes.len(), 1);

    let child_commit = parent.clone_cache();
    let raw_key2 = StorageKey::new(i32::MIN, vec![0xAB, 0x02]).to_array();
    child_commit
        .stage_commit_only_raw_writes(vec![(raw_key2.clone(), b"raw-2".to_vec())])
        .expect("stage commit raw");
    child_commit.commit();
    assert_eq!(parent.shared.inner.read().owned_raw_writes.len(), 2);
}

#[test]
fn raw_write_index_handles_bulk_owned_precedence_and_incremental_updates() {
    use std::collections::HashMap;

    let backing: Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>> = Arc::new(RwLock::new(HashMap::new()));
    let getter_map = Arc::clone(&backing);
    let multi_map = Arc::clone(&backing);
    let mut cache = PersistenceDataCache::new_with_store(
        false,
        Some(Arc::new(move |key| {
            getter_map
                .read()
                .get(&key.to_array())
                .cloned()
                .map(StorageItem::from_bytes)
        })),
        None,
    );
    cache.set_store_multi_get_raw(move |keys| {
        let guard = multi_map.read();
        keys.iter().map(|k| guard.get(*k).cloned()).collect()
    });

    // Stage 64 prefixed MPT-style nodes into RawWriteArena (> RAW_INDEX_LINEAR_THRESHOLD).
    let prefix = [0x00u8, 0x00, 0x00, 0x80, 0xf0];
    let suffixes: Vec<[u8; 4]> = (0u32..64).map(u32::to_be_bytes).collect();
    let values: Vec<Vec<u8>> = (0u32..64).map(|i| vec![b'a', (i & 0xff) as u8]).collect();
    cache
        .stage_bulk_raw_prefixed_nodes(
            &prefix,
            values.iter().map(Vec::len).sum(),
            suffixes
                .iter()
                .zip(values.iter())
                .map(|(s, v)| (s.as_slice(), v.as_slice())),
        )
        .expect("stage prefixed bulk");

    // Probe via contains_state_root_key_cached + try_get_uncached + try_multi_get_raw_uncached_for_state_root.
    let key10 = StorageKey::from_prefix_and_suffix(i32::MIN, 0xf0, &10u32.to_be_bytes());
    let raw10 = key10.to_array();
    let key_missing = StorageKey::from_prefix_and_suffix(i32::MIN, 0xf0, &999u32.to_be_bytes());
    let raw_missing = key_missing.to_array();
    assert!(cache.contains_state_root_key_cached(0xf0, &raw10));
    assert!(!cache.contains_state_root_key_cached(0xf0, &raw_missing));
    assert_eq!(
        cache.try_get_uncached(&key10).unwrap().to_value(),
        vec![b'a', 10]
    );

    // Overwrite key 10 via owned_raw_writes, then overwrite again via trailing bulk slice
    // (chronological last-write-wins demotes older owned writes before appending bulk).
    cache
        .stage_bulk_raw_write(raw10.clone(), b"owned-first".to_vec())
        .expect("stage owned overwrite");
    cache
        .stage_bulk_raw_slice(&raw10, b"bulk-later")
        .expect("stage trailing bulk");
    // Also overwrite key 20 via trailing bulk slice, then via owned write (later owned wins).
    let key20 = StorageKey::from_prefix_and_suffix(i32::MIN, 0xf0, &20u32.to_be_bytes());
    let raw20 = key20.to_array();
    cache
        .stage_bulk_raw_slice(&raw20, b"bulk-updated")
        .expect("stage bulk update");
    cache
        .stage_bulk_raw_write(raw20.clone(), b"owned-later".to_vec())
        .expect("stage owned update");

    let fetched = cache
        .try_multi_get_raw_uncached_for_state_root(&[&raw10, &raw20, &raw_missing])
        .expect("raw multi_get");
    assert_eq!(fetched[0].as_deref(), Some(b"bulk-later".as_slice()));
    assert_eq!(fetched[1].as_deref(), Some(b"owned-later".as_slice()));
    assert_eq!(fetched[2], None);

    // Clear on reset must invalidate the index cleanly.
    cache.reset();
    assert!(!cache.contains_state_root_key_cached(0xf0, &raw10));
}

#[test]
fn memory_store_commit_preserves_owned_raw_over_bulk_raw_precedence() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{Store, StoreCache};

    let key = StorageKey::from_prefix_and_suffix(i32::MIN, 0xf0, b"precedence-key");
    let raw_key = key.to_array();
    let key2 = StorageKey::from_prefix_and_suffix(i32::MIN, 0xf0, b"precedence-key-2");
    let raw_key2 = key2.to_array();

    // Case 1: shared commit path (`with_tracked_and_owned_raw_entries`).
    let store_shared = Arc::new(MemoryStore::new());
    let mut cache_shared = StoreCache::new_from_snapshot(store_shared.snapshot());
    assert!(cache_shared.data_cache().can_stage_bulk_raw_writes());
    cache_shared
        .data_cache()
        .stage_bulk_raw_slice(&raw_key, b"bulk-initial")
        .expect("stage bulk");
    cache_shared
        .data_cache()
        .stage_bulk_raw_write(raw_key.clone(), b"owned-mid".to_vec())
        .expect("stage owned");
    cache_shared
        .data_cache()
        .stage_bulk_raw_slice(&raw_key, b"bulk-last")
        .expect("stage trailing bulk");
    cache_shared
        .data_cache()
        .stage_bulk_raw_slice(&raw_key2, b"bulk-first")
        .expect("stage bulk 2");
    cache_shared
        .data_cache()
        .stage_bulk_raw_write(raw_key2.clone(), b"owned-last".to_vec())
        .expect("stage owned 2");
    assert_eq!(
        cache_shared
            .try_get(&key)
            .expect("in-cache read")
            .to_value(),
        b"bulk-last"
    );
    assert_eq!(
        cache_shared
            .try_get(&key2)
            .expect("in-cache read 2")
            .to_value(),
        b"owned-last"
    );
    cache_shared.try_commit().expect("shared commit");
    assert_eq!(
        store_shared
            .try_get(&key)
            .expect("committed value")
            .to_value(),
        b"bulk-last"
    );
    assert_eq!(
        store_shared
            .try_get(&key2)
            .expect("committed value 2")
            .to_value(),
        b"owned-last"
    );

    // Case 2: exclusive owned commit path (`drain_owned_entry_changes`).
    let store_owned = Arc::new(MemoryStore::new());
    let mut cache_owned = StoreCache::new_from_snapshot(store_owned.snapshot());
    assert!(cache_owned.data_cache().can_stage_bulk_raw_writes());
    cache_owned
        .data_cache()
        .stage_bulk_raw_slice(&raw_key, b"bulk-initial")
        .expect("stage bulk");
    cache_owned
        .data_cache()
        .stage_bulk_raw_write(raw_key.clone(), b"owned-mid".to_vec())
        .expect("stage owned");
    cache_owned
        .data_cache()
        .stage_bulk_raw_slice(&raw_key, b"bulk-last")
        .expect("stage trailing bulk");
    cache_owned
        .data_cache()
        .stage_bulk_raw_slice(&raw_key2, b"bulk-first")
        .expect("stage bulk 2");
    cache_owned
        .data_cache()
        .stage_bulk_raw_write(raw_key2.clone(), b"owned-last".to_vec())
        .expect("stage owned 2");
    cache_owned
        .try_commit_releasing_read_pin()
        .expect("owned commit");
    assert_eq!(
        store_owned
            .try_get(&key)
            .expect("committed value")
            .to_value(),
        b"bulk-last"
    );
    assert_eq!(
        store_owned
            .try_get(&key2)
            .expect("committed value 2")
            .to_value(),
        b"owned-last"
    );
}

#[test]
fn stage_bulk_raw_prefixed_nodes_short_prefix_updates_prefix_mask() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{Store, StoreCache};

    let store = Arc::new(MemoryStore::new());
    let store_cache = StoreCache::new_from_snapshot(store.snapshot());
    let cache = store_cache.data_cache();
    assert!(cache.can_stage_bulk_raw_writes());

    // 4-byte prefix (contract id only, < 5 bytes) where the 5th byte lives in each suffix.
    let short_prefix = i32::MIN.to_le_bytes();
    let suffix_a = [0xf0u8, 0x01, 0x02, 0x03];
    let suffix_b = [0xf1u8, 0x04, 0x05, 0x06];
    cache
        .stage_bulk_raw_prefixed_nodes(
            &short_prefix,
            10,
            [
                (suffix_a.as_slice(), b"val-a".as_slice()),
                (suffix_b.as_slice(), b"val-b".as_slice()),
            ]
            .into_iter(),
        )
        .expect("stage short prefix");

    let key_a = StorageKey::from_prefix_and_suffix(i32::MIN, 0xf0, &[0x01, 0x02, 0x03]);
    let key_b = StorageKey::from_prefix_and_suffix(i32::MIN, 0xf1, &[0x04, 0x05, 0x06]);
    let raw_a = key_a.to_array();
    let raw_b = key_b.to_array();
    assert!(cache.contains_state_root_key_cached(0xf0, &raw_a));
    assert!(cache.contains_state_root_key_cached(0xf1, &raw_b));
    assert_eq!(cache.try_get_uncached(&key_a).unwrap().to_value(), b"val-a");
    assert_eq!(cache.try_get_uncached(&key_b).unwrap().to_value(), b"val-b");
    let multi = cache
        .try_multi_get_raw_uncached_for_state_root(&[&raw_a, &raw_b])
        .expect("multi get");
    assert_eq!(multi[0].as_deref(), Some(b"val-a".as_slice()));
    assert_eq!(multi[1].as_deref(), Some(b"val-b".as_slice()));
}

#[test]
fn merge_from_child_and_children_ignore_cloned_self_handle() {
    let cache = PersistenceDataCache::new(false);
    let key = StorageKey::new(1, b"self-key".to_vec());
    cache.add(key.clone(), StorageItem::from_bytes(b"intact".to_vec()));

    let alias = cache.clone();
    cache.merge_from_child(&alias);
    cache.merge_from_children(&[Arc::new(cache.clone()), Arc::new(alias)]);

    assert_eq!(
        cache
            .try_get(&key)
            .expect("value must survive self-merge")
            .to_value(),
        b"intact"
    );
}

#[test]
fn merge_from_children_preserves_delete_then_readd_on_backing_key() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::write_store::WriteStore;

    let mut store = MemoryStore::new();
    let key = StorageKey::new(-5, [vec![0x14], vec![0xab; 20]].concat());
    store
        .put(key.to_array(), b"v0-initial".to_vec())
        .expect("seed backing store");

    let make_parent = || {
        let store = store.clone();
        Arc::new(PersistenceDataCache::new_with_config(
            false,
            Some(Arc::new(move |k| {
                store.try_get(&k.to_array()).map(StorageItem::from_bytes)
            })),
            None,
            untracked_read_config(),
        ))
    };
    let parent = make_parent();

    // Mirror Block-STM: `child_1` deletes the backing-store key without mirroring
    // `TrackState::None` in `parent.dictionary`.
    let child_1 = Arc::new(parent.clone_cache_from_arc());
    child_1.delete(&key);
    assert_eq!(state_of(&child_1, &key), Some(TrackState::Deleted));
    assert_eq!(state_of(&parent, &key), None);

    // `child_2` executes against `comp_state` after `child_1`, observes absence,
    // and records `TrackState::Added` with `v1-readded`.
    let comp_state = Arc::new(parent.clone_cache_from_arc());
    comp_state.merge_tracked_items(&child_1.tracked_items());
    let child_2 = Arc::new(comp_state.clone_cache_from_arc());
    assert!(child_2.try_get(&key).is_none());
    child_2.add(key.clone(), item(b"v1-readded"));
    assert_eq!(state_of(&child_2, &key), Some(TrackState::Added));

    // Merging `[child_1, child_2]` must drain `child_1`'s deferred delete BEFORE
    // merging `child_2`'s `Added`, leaving `TrackState::Changed` with `v1-readded`.
    parent.merge_from_children(&[child_1, child_2]);

    assert_eq!(state_of(&parent, &key), Some(TrackState::Changed));
    assert_eq!(
        parent
            .try_get(&key)
            .expect("re-added key must survive")
            .to_value(),
        b"v1-readded"
    );
    assert_eq!(
        parent.extract_raw_changes(),
        vec![(key.to_array(), Some(b"v1-readded".to_vec()))]
    );

    // Also verify `merge_entries_batch` respects delete-then-readd order on a fresh parent.
    let parent_batch = make_parent();
    parent_batch.merge_entries_batch(
        vec![
            (
                key.clone(),
                Trackable::new(StorageItem::default(), TrackState::Deleted),
            ),
            (
                key.clone(),
                Trackable::new(item(b"v2-batch"), TrackState::Added),
            ),
        ],
        2,
    );
    assert_eq!(state_of(&parent_batch, &key), Some(TrackState::Changed));
    assert_eq!(
        parent_batch
            .try_get(&key)
            .expect("batch re-added key must survive")
            .to_value(),
        b"v2-batch"
    );
}

#[test]
fn observed_empty_backing_find_notifies_access_observer() {
    use crate::persistence::ReadOnlyStore;
    use crate::persistence::providers::MemoryStore;

    struct RecordingObserver {
        finds: parking_lot::Mutex<Vec<(Option<StorageKey>, Vec<StorageKey>)>>,
    }

    impl StorageAccessObserver for RecordingObserver {
        fn on_read(&self, _key: &StorageKey, _present: bool) {}
        fn on_find(&self, prefix: Option<&StorageKey>, returned_keys: &[StorageKey]) {
            self.finds
                .lock()
                .push((prefix.cloned(), returned_keys.to_vec()));
        }
        fn on_write(&self, _key: &StorageKey) {}
    }

    let store = MemoryStore::new();
    let mut parent = PersistenceDataCache::new_with_config(
        false,
        {
            let store = store.clone();
            Some(Arc::new(move |key| {
                store.try_get(&key.to_array()).map(StorageItem::from_bytes)
            }))
        },
        None,
        DataCacheConfig::default(),
    );
    parent.set_store_seek(move |prefix, start, direction, limit| {
        store.seek_limited(prefix, start, direction, limit)
    });
    let parent = Arc::new(parent);

    let observer = Arc::new(RecordingObserver {
        finds: parking_lot::Mutex::new(Vec::new()),
    });
    let child = parent.clone_cache_from_arc();
    child.set_access_observer(Some(observer.clone()));

    let prefix = StorageKey::new(42, vec![0xaa, 0xbb]);
    let rows = child
        .fetch_backing_page(Some(&prefix), None, None, SeekDirection::Forward, 64)
        .expect("backing seek should succeed");
    assert!(rows.is_empty());

    let recorded = observer.finds.lock();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0.as_ref(), Some(&prefix));
    assert!(recorded[0].1.is_empty());
}

#[test]
fn delete_unchecked_deletes_backing_entry_without_prior_read() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::write_store::WriteStore;
    use std::sync::atomic::AtomicUsize;

    let mut store = MemoryStore::new();
    let key = StorageKey::new(i32::MIN, vec![0xf5, 0, 0, 0, 1]);
    store
        .put(key.to_array(), b"journal".to_vec())
        .expect("seed backing store");

    let reads = Arc::new(AtomicUsize::new(0));
    let reads_ref = Arc::clone(&reads);
    let store_read = store.clone();
    let cache = PersistenceDataCache::new_with_config(
        false,
        Some(Arc::new(move |k| {
            reads_ref.fetch_add(1, Ordering::Relaxed);
            store_read
                .try_get(&k.to_array())
                .map(StorageItem::from_bytes)
        })),
        None,
        untracked_read_config(),
    );

    cache
        .delete_unchecked(key.clone())
        .expect("delete_unchecked");
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert_eq!(state_of(&cache, &key), Some(TrackState::Deleted));
}

#[test]
fn bounded_scan_keeps_short_and_contract_zero_keys_distinct() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;

    let cache = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
    let dc = cache.data_cache();
    let short = StorageKey::from_bytes(&[0]);
    let full = StorageKey::new(0, vec![0]);
    dc.add(short.clone(), item(&[1]));
    dc.add(full.clone(), item(&[2]));
    assert_ne!(short, full);
    let rows = dc.seek_limited(Some(&short), None, SeekDirection::Forward, 2);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, short);
    assert_eq!(rows[1].0, full);
}

#[test]
fn state_root_scans_match_point_reads_before_and_after_commit() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;

    let store = MemoryStore::new();
    let prefix = StorageKey::new(i32::MIN, vec![5]);
    let key = |n| StorageKey::new(i32::MIN, vec![5, n]);
    let mut seed = StoreCache::new_from_snapshot(store.snapshot());
    for n in [1, 2, 4, 5] {
        seed.add(key(n), item(&[n]));
    }
    seed.try_commit().unwrap();

    let mut cache = StoreCache::new_from_snapshot(store.snapshot());
    let dc = cache.data_cache();
    dc.try_update(key(2), item(&[20])).unwrap();
    dc.try_delete(&key(4)).unwrap();
    dc.stage_bulk_raw_slice(&key(2).to_array(), &[21]).unwrap();
    dc.stage_bulk_raw_slice(&key(3).to_array(), &[30]).unwrap();
    dc.stage_bulk_raw_write(key(2).to_array(), vec![22])
        .unwrap();
    dc.stage_bulk_raw_slice(&key(2).to_array(), &[23]).unwrap();
    dc.stage_bulk_raw_singleton_write(key(3).to_array(), vec![31])
        .unwrap();
    dc.stage_bulk_raw_slice(&StorageKey::new(i32::MIN, vec![6, 1]).to_array(), &[60])
        .unwrap();

    let check = |view: &PersistenceDataCache| {
        for direction in [SeekDirection::Forward, SeekDirection::Backward] {
            let mut expected = vec![
                (key(1), vec![1]),
                (key(2), vec![23]),
                (key(3), vec![31]),
                (key(5), vec![5]),
            ];
            if direction == SeekDirection::Backward {
                expected.reverse();
            }
            for (k, v) in &expected {
                assert_eq!(view.get(k).unwrap().to_value(), *v);
            }
            let rows = view
                .find(Some(&prefix), direction)
                .map(|(k, v)| (k, v.to_value()))
                .collect::<Vec<_>>();
            assert_eq!(rows, expected);
            let live = view
                .find_live_items(Some(&prefix), direction)
                .map(|(k, v)| (k, v.read().to_value()))
                .collect::<Vec<_>>();
            assert_eq!(live, expected);
            for skip in 0..=expected.len() {
                let start = skip.checked_sub(1).map(|i| &expected[i].0);
                let page = view
                    .seek_limited(Some(&prefix), start, direction, 2)
                    .into_iter()
                    .map(|(k, v)| (k, v.to_value()))
                    .collect::<Vec<_>>();
                assert_eq!(page, &expected[skip..(skip + 2).min(expected.len())]);
            }
        }
    };
    check(dc);
    check(&dc.clone_cache());
    cache.try_commit().unwrap();
    check(StoreCache::new_from_snapshot(store.snapshot()).data_cache());
}

#[test]
#[cfg(feature = "mdbx")]
fn mixed_state_root_pages_match_an_independent_byte_map_on_mdbx() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::{MdbxConfig, MdbxStoreProvider};

    let dir = tempfile::tempdir().unwrap();
    let mut config = MdbxConfig::default().with_max_map_size(128 * 1024 * 1024);
    config.storage.path = dir.path().to_path_buf();
    let store = MdbxStoreProvider::new(config).open_mdbx_store("").unwrap();
    let key = |i: u8| StorageKey::new(i32::MIN, vec![i % 4 * 64 + 5, i]);
    let mut expected = BTreeMap::new();
    let mut seed = StoreCache::new_from_snapshot(store.snapshot());
    for i in 0..96 {
        seed.add(key(i), item(&[0, i]));
        expected.insert(key(i).to_array(), vec![0, i]);
    }
    seed.try_commit().unwrap();
    let mut cache = StoreCache::new_from_snapshot(store.snapshot());
    let dc = cache.data_cache();
    // All four prefixes collide in the 64-bit mask. Mix holes, duplicate
    // writes and repeated keys in different raw buffers across page edges.
    for i in (0..128).rev() {
        let bytes = key(i).to_array();
        if i % 3 == 0 {
            dc.delete_unchecked(key(i)).unwrap();
            expected.remove(&bytes);
        } else if i % 5 == 0 {
            dc.try_update(key(i), item(&[1, i])).unwrap();
            expected.insert(bytes.clone(), vec![1, i]);
        }
        if i % 7 == 0 {
            dc.stage_bulk_raw_singleton_write(bytes.clone(), vec![4, i])
                .unwrap();
            expected.insert(bytes.clone(), vec![4, i]);
        }
        if i % 2 == 0 {
            dc.stage_bulk_raw_write(bytes.clone(), vec![3, i]).unwrap();
            expected.insert(bytes.clone(), vec![3, i]);
        }
        if i % 5 == 0 {
            dc.stage_bulk_raw_slice(&bytes, &[2, i]).unwrap();
            expected.insert(bytes, vec![2, i]);
        }
    }
    let check = |view: &PersistenceDataCache| {
        for i in 0..128 {
            assert_eq!(
                view.get(&key(i)).map(|v| v.to_value()),
                expected.get(&key(i).to_array()).cloned()
            );
        }
        for prefix in [vec![], vec![5], vec![197]] {
            let prefix = StorageKey::new(i32::MIN, prefix);
            let mut wanted: Vec<_> = expected
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix.to_array()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for direction in [SeekDirection::Forward, SeekDirection::Backward] {
                let encode = |(k, v): (StorageKey, StorageItem)| (k.to_array(), v.to_value());
                let all: Vec<_> = view.find(Some(&prefix), direction).map(encode).collect();
                assert_eq!(all, wanted);
                for limit in [1, 7, 32] {
                    let mut start = None;
                    for page in wanted.chunks(limit).chain(std::iter::once(&[][..])) {
                        let rows =
                            view.seek_limited(Some(&prefix), start.as_ref(), direction, limit);
                        start = rows.last().map(|(k, _)| k.clone());
                        assert_eq!(rows.into_iter().map(encode).collect::<Vec<_>>(), page);
                    }
                }
                wanted.reverse();
            }
        }
    };
    check(dc);
    check(&dc.clone_cache());
    cache.try_commit().unwrap();
    check(StoreCache::new_from_snapshot(store.snapshot()).data_cache());
}

#[test]
fn raw_only_scans_page_in_serialized_order_without_commit_only_ledger_writes() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;

    let cache = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
    let dc = cache.data_cache();
    let key = |n| StorageKey::new(i32::MIN, vec![5, n]);
    for n in [6, 3, 1, 4, 5, 2, 3] {
        dc.stage_bulk_raw_slice(&key(n).to_array(), &[n]).unwrap();
    }
    dc.stage_bulk_raw_write(key(3).to_array(), vec![33])
        .unwrap();
    dc.stage_commit_only_raw_writes(vec![(StorageKey::new(-4, vec![5]).to_array(), vec![7])])
        .unwrap();

    for prefix in [
        None,
        Some(StorageKey::from_bytes(&[0, 0, 0])),
        Some(StorageKey::new(i32::MIN, vec![5])),
    ] {
        let prefix = prefix.as_ref();
        assert_eq!(dc.find(prefix, SeekDirection::Forward).count(), 6);
        for direction in [SeekDirection::Forward, SeekDirection::Backward] {
            let expected: Vec<_> = dc
                .find(prefix, direction)
                .map(|(k, v)| (k, v.to_value()))
                .collect();
            for limit in [0, 1, 2, 6, usize::MAX] {
                let rows = dc
                    .seek_limited(prefix, Some(&key(4)), direction, limit)
                    .into_iter()
                    .map(|(k, v)| (k, v.to_value()))
                    .collect::<Vec<_>>();
                let expected = expected
                    .iter()
                    .skip_while(|(k, _)| *k != key(4))
                    .skip(1)
                    .take(limit)
                    .cloned()
                    .collect::<Vec<_>>();
                assert_eq!(rows, expected);
            }
        }
    }
    let unrelated = StorageKey::new(-4, vec![]);
    assert_eq!(dc.find(Some(&unrelated), SeekDirection::Forward).count(), 0);
}

#[test]
fn raw_state_root_put_supersedes_cached_tombstone() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;

    let cache = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
    let dc = cache.data_cache();
    let key = StorageKey::new(i32::MIN, vec![5, 42]);
    dc.delete_unchecked(key.clone()).unwrap();
    assert!(!dc.contains_cached(&key));
    dc.stage_bulk_raw_slice(&key.to_array(), &[7]).unwrap();
    assert_eq!(dc.get(&key).unwrap().to_value(), [7]);
    assert_eq!(dc.get_ref(&key).unwrap().to_value(), [7]);
    assert!(dc.contains_state_root_key_cached(5, &key.to_array()));
    assert!(dc.contains_cached(&key));
}

#[test]
fn overlay_read_precedence_matches_commit_order_across_all_arenas() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{Store, StoreCache};

    let store = Arc::new(MemoryStore::new());
    let mut cache = StoreCache::new_from_snapshot(store.snapshot());
    let dc = cache.data_cache();
    assert!(dc.can_stage_bulk_raw_writes());

    // StateRoot key (`i32::MIN`, prefix `0x05`) participates in all four arenas:
    // `dictionary` < `bulk_raw_writes` < `owned_raw_writes` < `singleton_raw_writes`.
    let key = StorageKey::new(i32::MIN, vec![0x05, 0x00, 0x00, 0x00, 0x2a]);
    let raw_key = key.to_array();
    let prefix = StorageKey::new(i32::MIN, vec![0x05]);

    dc.add(key.clone(), StorageItem::from_bytes(b"dict-v1".to_vec()));
    assert_eq!(
        dc.try_get(&key).map(|i| i.to_value()),
        Some(b"dict-v1".to_vec())
    );

    dc.stage_bulk_raw_slice(&raw_key, b"bulk-v2")
        .expect("stage bulk");
    assert_eq!(
        dc.try_get(&key).map(|i| i.to_value()),
        Some(b"bulk-v2".to_vec())
    );
    assert_eq!(
        dc.try_multi_get(std::slice::from_ref(&key))[0]
            .as_ref()
            .map(StorageItem::to_value),
        Some(b"bulk-v2".to_vec())
    );
    let snap_bulk = dc.capture_live_overlay_snapshot(Some(&prefix), None, SeekDirection::Forward);
    assert_eq!(
        snap_bulk
            .iter()
            .find(|(k, _)| k == &key)
            .and_then(|(_, v)| v.as_ref())
            .map(crate::persistence::OverlayStorageItem::to_value),
        Some(b"bulk-v2".to_vec())
    );

    dc.stage_bulk_raw_write(raw_key.clone(), b"owned-v3".to_vec())
        .expect("stage owned");
    assert_eq!(
        dc.try_get(&key).map(|i| i.to_value()),
        Some(b"owned-v3".to_vec())
    );

    dc.stage_bulk_raw_singleton_write(raw_key.clone(), b"singleton-v4".to_vec())
        .expect("stage singleton");
    assert_eq!(
        dc.try_get(&key).map(|i| i.to_value()),
        Some(b"singleton-v4".to_vec())
    );
    assert_eq!(
        dc.try_multi_get(std::slice::from_ref(&key))[0]
            .as_ref()
            .map(StorageItem::to_value),
        Some(b"singleton-v4".to_vec())
    );
    assert!(dc.contains_state_root_key_cached(0x05, &raw_key));
    let snap_singleton =
        dc.capture_live_overlay_snapshot(Some(&prefix), None, SeekDirection::Forward);
    assert_eq!(
        snap_singleton
            .iter()
            .find(|(k, _)| k == &key)
            .and_then(|(_, v)| v.as_ref())
            .map(crate::persistence::OverlayStorageItem::to_value),
        Some(b"singleton-v4".to_vec())
    );

    cache.commit();
    assert_eq!(
        store.try_get(&key).map(|i| i.to_value()),
        Some(b"singleton-v4".to_vec())
    );
}

#[test]
fn raw_commit_without_pre_read_preserves_post_commit_views() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    let mut store = MemoryStore::new();
    let key = StorageKey::create(i32::MIN, 4);
    store.put(key.to_array(), vec![1]).unwrap();
    let mut writer = StoreCache::new_from_snapshot(store.snapshot());
    let root = writer.data_cache_arc();
    assert!(root.pinned_view_for_contract(i32::MIN).is_some());
    root.stage_bulk_raw_slice(&key.to_array(), &[2]).unwrap();
    writer.try_commit().unwrap();
    assert_eq!(root.get(&key), Some(item(&[2])));
    assert_eq!(root.pinned_view_for_contract(i32::MIN), None);
    assert_eq!(
        root.seek_limited(Some(&key), None, SeekDirection::Forward, 1),
        vec![(key, item(&[2]))]
    );
}

#[test]
fn delete_readd_delete_after_commit_does_not_resurrect_snapshot() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    for unchecked in [false, true] {
        let mut store = MemoryStore::new();
        let key = StorageKey::new(7, b"k".to_vec());
        store.put(key.to_array(), vec![0xAA]).unwrap();
        let mut cache = StoreCache::new_from_snapshot(store.snapshot());
        cache.delete(key.clone());
        cache.try_commit().unwrap();
        assert_eq!(cache.get(&key), None);
        cache.add(key.clone(), item(&[0xBB]));
        assert_eq!(cache.get(&key), Some(item(&[0xBB])));
        if unchecked {
            cache.data_cache().delete_unchecked(key.clone()).unwrap();
        } else {
            cache.delete(key.clone());
        }
        assert_eq!(cache.get(&key), None, "unchecked={unchecked}");
    }
}

#[test]
fn delete_not_found_mirror_stays_noop() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    for mode in ["delete", "unchecked", "tombstone", "overlay"] {
        let mut store = MemoryStore::new();
        let key = StorageKey::new(7, b"k".to_vec());
        store.put(key.to_array(), vec![0xAA]).unwrap();
        let mut cache = StoreCache::new_from_snapshot(store.snapshot());
        cache.delete(key.clone());
        cache.try_commit().unwrap();
        assert_eq!(
            state_of(cache.data_cache(), &key),
            Some(TrackState::NotFound)
        );
        assert!(!cache.data_cache().has_pending_changes());

        match mode {
            "delete" => cache.delete(key.clone()),
            "unchecked" => cache.data_cache().delete_unchecked(key.clone()).unwrap(),
            "tombstone" => cache.data_cache().try_delete_tombstone(&key).unwrap(),
            _ => {
                let child = cache.data_cache_arc().clone_cache_from_arc();
                child.delete(&key);
                child.commit();
            }
        }
        assert!(!cache.data_cache().has_pending_changes(), "mode={mode}");
        assert_eq!(
            state_of(cache.data_cache(), &key),
            Some(TrackState::NotFound),
            "mode={mode}"
        );
        assert!(
            cache
                .data_cache()
                .tracked_items()
                .iter()
                .all(|(_, t)| t.state != TrackState::Deleted),
            "mode={mode}"
        );
        cache.add(key.clone(), item(&[0xBB]));
        assert_eq!(
            state_of(cache.data_cache(), &key),
            Some(TrackState::Added),
            "mode={mode}"
        );
    }
}

#[test]
fn write_paths_refresh_when_backing_store_changes() {
    use crate::persistence::{StoreCache, providers::MemoryStore, write_store::WriteStore};

    let mut store = MemoryStore::new();
    let k = StorageKey::new(7, b"k".to_vec());
    store.put(k.to_array(), vec![1]).unwrap();
    let backing: Arc<dyn Store> = Arc::new(store);
    let mut cache = StoreCache::new_from_store(Arc::clone(&backing), false);

    // Silent delete drop regression: delete -> commit -> external put -> delete -> commit.
    cache.delete(k.clone());
    cache.try_commit().unwrap();
    let mut ext = StoreCache::new_from_store(Arc::clone(&backing), false);
    ext.add(k.clone(), item(&[2]));
    ext.try_commit().unwrap();
    cache.delete(k.clone());
    cache.try_commit().unwrap();
    assert_eq!(backing.try_get(&k), None);

    // False InvalidState regression: add -> commit -> external delete -> try_add.
    cache.add(k.clone(), item(&[3]));
    cache.try_commit().unwrap();
    let mut ext2 = StoreCache::new_from_store(Arc::clone(&backing), false);
    ext2.delete(k.clone());
    ext2.try_commit().unwrap();
    cache.data_cache().try_add(k.clone(), item(&[4])).unwrap();
    cache.try_commit().unwrap();
    assert_eq!(backing.try_get(&k).unwrap().to_value(), vec![4]);

    // Stale in-place patch regression: external update before try_patch_value_in_place.
    let mut ext3 = StoreCache::new_from_store(Arc::clone(&backing), false);
    ext3.update(k.clone(), item(&[9]));
    ext3.try_commit().unwrap();
    let patched = cache.data_cache().try_patch_value_in_place(&k, |bytes| {
        bytes[0] = 10;
        true
    });
    assert!(!patched);
    assert_eq!(backing.try_get(&k).unwrap().to_value(), vec![9]);
}

#[test]
fn child_overlay_raw_write_survives_commit_over_dict_and_delete() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::store_cache::StoreCache;

    // 1. commit_parent path: add + raw write -> commit, delete + raw write -> commit.
    let store = Arc::new(MemoryStore::new());
    let parent = StoreCache::new_from_snapshot(store.snapshot());
    let child = parent.data_cache_arc().clone_cache_from_arc();
    let k1 = StorageKey::new(i32::MIN, vec![0x05, 0x01]);
    let k2 = StorageKey::new(i32::MIN, vec![0x05, 0x02]);
    child.add(k1.clone(), item(b"dict-v1"));
    child
        .stage_bulk_raw_slice(&k1.to_array(), b"raw-v2")
        .unwrap();
    child.add(k2.clone(), item(b"temp"));
    child.delete(&k2);
    child
        .stage_bulk_raw_slice(&k2.to_array(), b"raw-after-del")
        .unwrap();
    child.commit();
    assert_eq!(parent.try_get(&k1).unwrap().to_value(), b"raw-v2");
    assert_eq!(child.try_get(&k1).unwrap().to_value(), b"raw-v2");
    assert_eq!(parent.try_get(&k2).unwrap().to_value(), b"raw-after-del");
    assert_eq!(child.try_get(&k2).unwrap().to_value(), b"raw-after-del");

    // 2. commit_apply path keeps raw write mirror over dictionary entry.
    let applied = Arc::new(parking_lot::Mutex::new(Vec::<(StorageKey, Vec<u8>)>::new()));
    let applied_cb = Arc::clone(&applied);
    let mut cache =
        PersistenceDataCache::new_with_config(false, None, None, untracked_read_config());
    cache.commit_apply = Some(Arc::new(move |entries: &[(StorageKey, Trackable)]| {
        let mut out = applied_cb.lock();
        for (k, v) in entries {
            out.push((k.clone(), v.item.to_value()));
        }
    }));
    cache.add(k1.clone(), item(b"dict-v1"));
    cache
        .stage_bulk_raw_slice(&k1.to_array(), b"raw-apply")
        .unwrap();
    cache.commit();
    assert_eq!(cache.try_get(&k1).unwrap().to_value(), b"raw-apply");
    assert!(
        applied
            .lock()
            .iter()
            .any(|(k, v)| k == &k1 && v == b"raw-apply")
    );
}

#[test]
fn dict_update_and_delete_override_staged_raw_writes() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{Store, StoreCache};

    let store = Arc::new(MemoryStore::new());
    let mut cache = StoreCache::new_from_snapshot(store.snapshot());
    let k1 = StorageKey::new(i32::MIN, vec![0x05, 0x01]);
    let k2 = StorageKey::new(i32::MIN, vec![0x05, 0x02]);
    let k3 = StorageKey::new(i32::MIN, vec![0x05, 0x03]);

    cache
        .data_cache()
        .stage_bulk_raw_slice(&k1.to_array(), b"v1")
        .unwrap();
    assert!(
        cache
            .data_cache()
            .try_add(k1.clone(), item(b"dup"))
            .is_err()
    );
    assert_eq!(cache.get(&k1).unwrap().to_value(), b"v1");
    cache
        .data_cache()
        .try_update(k1.clone(), item(b"v2"))
        .unwrap();
    assert_eq!(cache.get(&k1).unwrap().to_value(), b"v2");

    cache
        .data_cache()
        .stage_bulk_raw_slice(&k2.to_array(), b"v1")
        .unwrap();
    cache.data_cache().delete_unchecked(k2.clone()).unwrap();
    assert!(cache.get(&k2).is_none());

    cache
        .data_cache()
        .stage_bulk_raw_slice(&k3.to_array(), b"v1")
        .unwrap();
    cache.data_cache().try_delete(&k3).unwrap();
    assert!(cache.get(&k3).is_none());

    cache.try_commit().unwrap();
    assert_eq!(store.try_get(&k1).unwrap().to_value(), b"v2");
    assert!(store.try_get(&k2).is_none());
    assert!(store.try_get(&k3).is_none());
}

#[test]
fn raw_write_commit_updates_live_cells() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{Store, StoreCache};

    let store = Arc::new(MemoryStore::new());
    let mut cache = StoreCache::new_from_snapshot(store.snapshot());
    let k = StorageKey::new(i32::MIN, vec![0x05, 0x01]);
    let prefix = StorageKey::new(i32::MIN, vec![0x05]);

    cache.add(k.clone(), item(b"v0"));
    cache.try_commit().unwrap();
    let _: Vec<_> = cache
        .data_cache()
        .find_live_items(Some(&prefix), SeekDirection::Forward)
        .collect();

    cache
        .data_cache()
        .stage_bulk_raw_slice(&k.to_array(), b"v1")
        .unwrap();
    cache.try_commit().unwrap();
    let rows: Vec<_> = cache
        .data_cache()
        .find_live_items(Some(&prefix), SeekDirection::Forward)
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.read().value(), b"v1");

    // Child overlay path.
    let parent = StoreCache::new_from_snapshot(store.snapshot());
    let child = parent.data_cache_arc().clone_cache_from_arc();
    child.add(k.clone(), item(b"c0"));
    child.commit();
    let _: Vec<_> = child
        .find_live_items(Some(&prefix), SeekDirection::Forward)
        .collect();
    child.stage_bulk_raw_slice(&k.to_array(), b"c1").unwrap();
    child.commit();
    let child_rows: Vec<_> = child
        .find_live_items(Some(&prefix), SeekDirection::Forward)
        .collect();
    assert_eq!(child_rows.len(), 1);
    assert_eq!(child_rows[0].1.read().value(), b"c1");
}

#[test]
fn try_patch_in_place_preserves_staged_raw_writes() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{Store, StoreCache};

    let store = Arc::new(MemoryStore::new());
    let mut cache = StoreCache::new_from_snapshot(store.snapshot());
    let k_raw = StorageKey::new(i32::MIN, vec![0x06, 0x01]);
    cache
        .data_cache()
        .stage_bulk_raw_slice(&k_raw.to_array(), b"v1")
        .unwrap();
    assert!(
        !cache
            .data_cache()
            .try_patch_value_in_place(&k_raw, |_| true)
    );
    assert_eq!(cache.try_get(&k_raw).unwrap().to_value(), b"v1");
    cache.try_commit().unwrap();
    assert_eq!(
        store.snapshot().try_get(&k_raw.to_array()).as_deref(),
        Some(b"v1".as_slice())
    );

    let k_both = StorageKey::new(i32::MIN, vec![0x06, 0x02]);
    let old_val = vec![0x11u8; 40];
    cache.add(k_both.clone(), item(&old_val));
    cache
        .data_cache()
        .stage_bulk_raw_slice(&k_both.to_array(), b"raw-new")
        .unwrap();
    assert!(
        !cache
            .data_cache()
            .try_patch_value_in_place(&k_both, |bytes| {
                bytes[0] = 0x22;
                true
            })
    );
    assert_eq!(cache.try_get(&k_both).unwrap().to_value(), b"raw-new");
}

#[test]
fn update_then_delete_after_raw_stage_deletes_backing_key() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{Store, StoreCache};

    let store = Arc::new(MemoryStore::new());
    let k = StorageKey::new(i32::MIN, vec![0x07, 0x01]);
    {
        let mut init = StoreCache::new_from_snapshot(store.snapshot());
        init.add(k.clone(), item(b"v0"));
        init.try_commit().unwrap();
    }

    let mut cache = StoreCache::new_from_snapshot(store.snapshot());
    cache
        .data_cache()
        .stage_bulk_raw_slice(&k.to_array(), b"v1")
        .unwrap();
    cache.try_update(k.clone(), item(b"v2")).unwrap();
    cache.try_delete(k.clone()).unwrap();
    assert!(cache.try_get(&k).is_none());
    cache.try_commit().unwrap();
    assert!(store.snapshot().try_get(&k.to_array()).is_none());
}

#[test]
fn merge_child_delete_then_raw_write_survives_fast_and_batch_merge() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{Store, StoreCache};

    let k = StorageKey::new(i32::MIN, vec![0x08, 0x01]);
    // Single-child fast merge via commit_and_drain.
    let store1 = Arc::new(MemoryStore::new());
    {
        let mut init = StoreCache::new_from_snapshot(store1.snapshot());
        init.add(k.clone(), item(b"old"));
        init.try_commit().unwrap();
    }
    let mut parent1 = StoreCache::new_from_snapshot(store1.snapshot());
    let child1 = parent1.data_cache_arc().clone_cache_from_arc();
    child1.delete(&k);
    child1
        .stage_bulk_raw_slice(&k.to_array(), b"raw-after-del")
        .unwrap();
    assert_eq!(child1.try_get(&k).unwrap().to_value(), b"raw-after-del");
    child1.commit_and_drain().unwrap();
    assert_eq!(parent1.try_get(&k).unwrap().to_value(), b"raw-after-del");
    parent1.try_commit().unwrap();
    assert_eq!(
        store1.snapshot().try_get(&k.to_array()).as_deref(),
        Some(b"raw-after-del".as_slice())
    );

    // Multi-child batch merge via merge_from_children.
    let store2 = Arc::new(MemoryStore::new());
    {
        let mut init = StoreCache::new_from_snapshot(store2.snapshot());
        init.add(k.clone(), item(b"old"));
        init.try_commit().unwrap();
    }
    let mut parent2 = StoreCache::new_from_snapshot(store2.snapshot());
    let child2a = parent2.data_cache_arc().clone_cache_from_arc();
    child2a.delete(&k);
    child2a
        .stage_bulk_raw_slice(&k.to_array(), b"batch-raw-after-del")
        .unwrap();
    let child2b = parent2.data_cache_arc().clone_cache_from_arc();
    parent2
        .data_cache()
        .merge_from_children(&[Arc::new(child2a), Arc::new(child2b)]);
    assert_eq!(
        parent2.try_get(&k).unwrap().to_value(),
        b"batch-raw-after-del"
    );
    parent2.try_commit().unwrap();
    assert_eq!(
        store2.snapshot().try_get(&k.to_array()).as_deref(),
        Some(b"batch-raw-after-del".as_slice())
    );
}

#[test]
fn cross_tier_raw_writes_preserve_last_write_wins() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;
    let k = StorageKey::create(i32::MIN, 0x05);

    // Single cache: owned -> slice.
    let store1 = Arc::new(MemoryStore::new());
    let mut c1 = StoreCache::new_from_snapshot(store1.snapshot());
    c1.data_cache()
        .stage_bulk_raw_write(k.to_array(), b"v1".to_vec())
        .unwrap();
    c1.data_cache()
        .stage_bulk_raw_slice(&k.to_array(), b"v2")
        .unwrap();
    assert_eq!(c1.try_get(&k).unwrap().to_value(), b"v2");
    c1.try_commit().unwrap();
    assert_eq!(
        store1.snapshot().try_get(&k.to_array()).as_deref(),
        Some(b"v2".as_slice())
    );

    // Single cache: singleton -> slice -> owned -> slice.
    let store2 = Arc::new(MemoryStore::new());
    let mut c2 = StoreCache::new_from_snapshot(store2.snapshot());
    c2.data_cache()
        .stage_bulk_raw_singleton_write(k.to_array(), b"s1".to_vec())
        .unwrap();
    c2.data_cache()
        .stage_bulk_raw_slice(&k.to_array(), b"s2")
        .unwrap();
    assert_eq!(c2.try_get(&k).unwrap().to_value(), b"s2");
    c2.data_cache()
        .stage_bulk_raw_singleton_write(k.to_array(), b"s3".to_vec())
        .unwrap();
    c2.data_cache()
        .stage_bulk_raw_write(k.to_array(), b"s4".to_vec())
        .unwrap();
    assert_eq!(c2.try_get(&k).unwrap().to_value(), b"s4");
    c2.try_commit().unwrap();
    assert_eq!(
        store2.snapshot().try_get(&k.to_array()).as_deref(),
        Some(b"s4".as_slice())
    );

    // Parent singleton + child slice.
    let store3 = Arc::new(MemoryStore::new());
    let mut parent = StoreCache::new_from_snapshot(store3.snapshot());
    parent
        .data_cache()
        .stage_bulk_raw_singleton_write(k.to_array(), b"p1".to_vec())
        .unwrap();
    let child = parent.data_cache_arc().clone_cache_from_arc();
    child.stage_bulk_raw_slice(&k.to_array(), b"c2").unwrap();
    assert_eq!(child.try_get(&k).unwrap().to_value(), b"c2");
    child.commit_and_drain().unwrap();
    assert_eq!(parent.try_get(&k).unwrap().to_value(), b"c2");
    parent.try_commit().unwrap();
    assert_eq!(
        store3.snapshot().try_get(&k.to_array()).as_deref(),
        Some(b"c2".as_slice())
    );
}

#[test]
fn commit_only_raw_writes_preserve_chronology() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;
    let k = StorageKey::create(i32::MIN, 0x05);

    // singleton -> stage_commit_only_raw_writes
    let store1 = Arc::new(MemoryStore::new());
    let mut c1 = StoreCache::new_from_snapshot(store1.snapshot());
    c1.data_cache()
        .stage_bulk_raw_singleton_write(k.to_array(), b"s1".to_vec())
        .unwrap();
    c1.data_cache()
        .stage_commit_only_raw_writes(vec![(k.to_array(), b"c1".to_vec())])
        .unwrap();
    c1.try_commit().unwrap();
    assert_eq!(
        store1.snapshot().try_get(&k.to_array()).as_deref(),
        Some(b"c1".as_slice())
    );

    // singleton -> stage_commit_only_raw_writes_iter
    let store2 = Arc::new(MemoryStore::new());
    let mut c2 = StoreCache::new_from_snapshot(store2.snapshot());
    c2.data_cache()
        .stage_bulk_raw_singleton_write(k.to_array(), b"s2".to_vec())
        .unwrap();
    c2.data_cache()
        .stage_commit_only_raw_writes_iter(std::iter::once((k.to_array(), b"i2".to_vec())))
        .unwrap();
    c2.try_commit().unwrap();
    assert_eq!(
        store2.snapshot().try_get(&k.to_array()).as_deref(),
        Some(b"i2".as_slice())
    );

    // singleton + owned -> stage_commit_only_raw_arena
    let store3 = Arc::new(MemoryStore::new());
    let mut c3 = StoreCache::new_from_snapshot(store3.snapshot());
    c3.data_cache()
        .stage_bulk_raw_singleton_write(k.to_array(), b"s3".to_vec())
        .unwrap();
    let mut arena = crate::persistence::data_cache::RawWriteArena::default();
    arena.push(&k.to_array(), b"a3");
    c3.data_cache().stage_commit_only_raw_arena(arena).unwrap();
    c3.try_commit().unwrap();
    assert_eq!(
        store3.snapshot().try_get(&k.to_array()).as_deref(),
        Some(b"a3".as_slice())
    );
}

#[test]
fn concurrent_reader_sees_demoted_singleton() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = Arc::new(MemoryStore::new());
    let cache = StoreCache::new_from_snapshot(store.snapshot());
    let dc = cache.data_cache_arc();
    let k = StorageKey::create(i32::MIN, 0x05);
    let k2 = StorageKey::create(i32::MIN, 0x06);
    let raw_k = k.to_array();
    let raw_k2 = k2.to_array();
    dc.stage_bulk_raw_singleton_write(raw_k.clone(), b"live".to_vec())
        .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let dc_r = Arc::clone(&dc);
        let k_r = k.clone();
        let raw_r = raw_k.clone();
        let done_r = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            while !done_r.load(Ordering::Relaxed) {
                assert!(
                    dc_r.get(&k_r).is_some(),
                    "reader missed continuously present key during demotion"
                );
                assert!(
                    dc_r.contains_state_root_key_cached(0x05, &raw_r),
                    "contains_state_root_key_cached missed key during demotion"
                );
            }
        }));
    }

    for i in 0..200u32 {
        dc.stage_bulk_raw_singleton_write(raw_k.clone(), b"live".to_vec())
            .unwrap();
        dc.stage_bulk_raw_slice(&raw_k2, &i.to_le_bytes()).unwrap();
    }
    done.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn concurrent_reader_sees_child_raw_key_across_commit() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = Arc::new(MemoryStore::new());
    let parent = StoreCache::new_from_snapshot(store.snapshot());
    let child = Arc::new(parent.data_cache_arc().clone_cache_from_arc());
    let k = StorageKey::create(i32::MIN, 0x05);
    let raw_k = k.to_array();
    child
        .stage_bulk_raw_singleton_write(raw_k.clone(), b"v0".to_vec())
        .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let ch = Arc::clone(&child);
        let k_r = k.clone();
        let raw_r = raw_k.clone();
        let done_r = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            while !done_r.load(Ordering::Relaxed) {
                assert!(
                    ch.get(&k_r).is_some(),
                    "child.get missed raw key during commit"
                );
                assert!(
                    ch.has_state_root_prefix_staged(0x05),
                    "has_state_root_prefix_staged missed prefix during commit"
                );
                assert!(
                    ch.contains_state_root_key_cached(0x05, &raw_r),
                    "contains_state_root_key_cached missed key during commit"
                );
            }
        }));
    }

    for i in 1..=200u32 {
        child
            .stage_bulk_raw_singleton_write(raw_k.clone(), i.to_le_bytes().to_vec())
            .unwrap();
        child.commit();
    }
    done.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn concurrent_find_and_overlay_snapshot_survive_commit_and_merge() {
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::{SeekDirection, StoreCache};
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = Arc::new(MemoryStore::new());
    let root = StoreCache::new_from_snapshot(store.snapshot());
    let parent = root.data_cache_arc();
    let child = Arc::new(parent.clone_cache_from_arc());
    let k = StorageKey::create(i32::MIN, 0x07);
    let raw_k = k.to_array();
    let prefix = StorageKey::create(i32::MIN, 0x07);
    child
        .stage_bulk_raw_singleton_write(raw_k.clone(), b"init".to_vec())
        .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..2 {
        let ch = Arc::clone(&child);
        let p = prefix.clone();
        let k_r = k.clone();
        let d = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            while !d.load(Ordering::Relaxed) {
                let rows: Vec<_> = ch.find(Some(&p), SeekDirection::Forward).collect();
                assert!(
                    rows.iter().any(|(rk, _)| rk == &k_r),
                    "find missed raw key across commit/merge"
                );
                let snap = ch.capture_live_overlay_snapshot(Some(&p), None, SeekDirection::Forward);
                assert!(
                    snap.iter().any(|(rk, item)| rk == &k_r && item.is_some()),
                    "capture_live_overlay_snapshot missed raw key across commit/merge"
                );
                let _ = ch.immutable_backing_view();
                let _ = ch.has_pending_changes();
            }
        }));
    }

    for i in 1..=100u32 {
        child
            .stage_bulk_raw_singleton_write(raw_k.clone(), i.to_le_bytes().to_vec())
            .unwrap();
        child.commit();
        parent.merge_from_child(&child);
        // Re-stage immediately on child so key remains continuously visible on `child` -> `parent`.
        child
            .stage_bulk_raw_singleton_write(raw_k.clone(), i.to_le_bytes().to_vec())
            .unwrap();
    }
    done.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn concurrent_child_merge_keeps_key_visible_on_child() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = Arc::new(MemoryStore::new());
    let root = StoreCache::new_from_snapshot(store.snapshot());
    let parent = root.data_cache_arc();
    let child = Arc::new(parent.clone_cache_from_arc());
    let k = StorageKey::create(i32::MIN, 0x09);
    let raw_k = k.to_array();
    child
        .stage_bulk_raw_singleton_write(raw_k.clone(), b"seed".to_vec())
        .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let ch = Arc::clone(&child);
        let k_r = k.clone();
        let d = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            while !d.load(Ordering::Relaxed) {
                assert!(
                    ch.get(&k_r).is_some(),
                    "child.get observed visibility gap during merge_from_child"
                );
            }
        }));
    }

    for i in 1..=200u32 {
        parent.merge_from_child(&child);
        child
            .stage_bulk_raw_singleton_write(raw_k.clone(), i.to_le_bytes().to_vec())
            .unwrap();
    }
    done.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn concurrent_merge_fresh_keys_keeps_scans_and_pending_visible() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    let store = Arc::new(MemoryStore::new());
    let root = StoreCache::new_from_snapshot(store.snapshot());
    let parent = root.data_cache_arc();
    let child = Arc::new(parent.clone_cache_from_arc());
    let seeded = Arc::new(AtomicU32::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let cid = 42i32;

    let mut readers = Vec::new();
    for _ in 0..3 {
        let ch = Arc::clone(&child);
        let s = Arc::clone(&seeded);
        let d = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            while !d.load(Ordering::Relaxed) {
                let target = s.load(Ordering::Acquire);
                if target == 0 {
                    continue;
                }
                let prefix = StorageKey::new(cid, target.to_le_bytes().to_vec());
                let found = ch.find(Some(&prefix), SeekDirection::Forward).next();
                assert!(
                    found.is_some(),
                    "find observed gap for key {target} during merge_from_child"
                );
                assert!(
                    ch.has_pending_contract_writes(cid),
                    "has_pending_contract_writes missed key {target}"
                );
                let raw_target = prefix.to_array();
                let plain = ch.scan_plain_contract_state();
                assert!(
                    plain.iter().any(|(k, _)| k == &raw_target),
                    "scan_plain_contract_state missed key {target}"
                );
            }
        }));
    }

    for i in 1..=150u32 {
        let k = StorageKey::new(cid, i.to_le_bytes().to_vec());
        child.add(k, StorageItem::from_bytes(i.to_le_bytes().to_vec()));
        seeded.store(i, Ordering::Release);
        parent.merge_from_child(&child);
    }
    done.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn concurrent_merge_vacant_delete_keeps_tombstone_visible() {
    use crate::persistence::StoreCache;
    use crate::persistence::providers::MemoryStore;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    let store = Arc::new(MemoryStore::new());
    {
        let mut snap = store.snapshot();
        let pending = Arc::get_mut(&mut snap).unwrap();
        for i in 1..=100u32 {
            let k = StorageKey::new(7, i.to_le_bytes().to_vec());
            pending.put(k.to_array(), b"old".to_vec()).unwrap();
        }
        pending.try_commit().unwrap();
    }
    let root = StoreCache::new_from_snapshot(store.snapshot());
    let parent = root.data_cache_arc();
    let child = Arc::new(parent.clone_cache_from_arc());
    let deleted = Arc::new(AtomicU32::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let ch = Arc::clone(&child);
    let del = Arc::clone(&deleted);
    let d = Arc::clone(&done);
    let reader = std::thread::spawn(move || {
        while !d.load(Ordering::Relaxed) {
            let target = del.load(Ordering::Acquire);
            if target == 0 {
                continue;
            }
            let k_r = StorageKey::new(7, target.to_le_bytes().to_vec());
            assert!(
                ch.get(&k_r).is_none(),
                "deleted key {target} reappeared during merge_from_child"
            );
        }
    });

    for i in 1..=100u32 {
        let k = StorageKey::new(7, i.to_le_bytes().to_vec());
        child.delete(&k);
        deleted.store(i, Ordering::Release);
        parent.merge_from_child(&child);
        assert!(parent.get(&k).is_none());
        assert!(child.get(&k).is_none());
    }
    done.store(true, Ordering::Relaxed);
    reader.join().unwrap();
}

#[test]
fn stage_array_notifies_observer_on_mid_batch_error() {
    struct LogObserver(parking_lot::Mutex<Vec<StorageKey>>);
    impl StorageAccessObserver for LogObserver {
        fn on_read(&self, _key: &StorageKey, _present: bool) {}
        fn on_write(&self, key: &StorageKey) {
            self.0.lock().push(key.clone());
        }
        fn on_find(&self, _prefix: Option<&StorageKey>, _returned_keys: &[StorageKey]) {}
    }

    let cache = PersistenceDataCache::new(false);
    let observer = Arc::new(LogObserver(parking_lot::Mutex::new(Vec::new())));
    cache.set_access_observer(Some(observer.clone()));
    let k = StorageKey::new(7, b"dup".to_vec());
    let err = cache.try_stage_array_with_hints([
        (k.clone(), item(b"1"), false),
        (k.clone(), item(b"2"), false),
    ]);
    assert!(err.is_err());
    assert_eq!(*observer.0.lock(), vec![k]);
}
