use super::*;
use neo_storage::persistence::{DeltaRecordingStore, RangeOverlayStore, SeekDirection};

fn state_rows() -> Vec<(Vec<u8>, Vec<u8>)> {
    // Serialized order differs from signed contract ID order.
    vec![
        (StorageKey::from_slice(256, &[]).to_array(), vec![]),
        (StorageKey::create(1, 0).to_array(), vec![0]),
        (
            StorageKey::from_slice(1, &[0; 64]).to_array(),
            vec![7; 4096],
        ),
        (StorageKey::create(-6, 0xff).to_array(), vec![0, 1, 0]),
    ]
}

fn rows(store: &Arc<dyn Store>) -> Vec<(Vec<u8>, Vec<u8>)> {
    store
        .snapshot()
        .find(None, SeekDirection::Forward)
        .collect()
}

#[test]
fn state_rows_match_on_direct_and_snapshot_only_stores() {
    let entries = state_rows();
    let direct: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let fallback: Arc<dyn Store> = Arc::new(DeltaRecordingStore::new());
    let old = direct.snapshot();
    for store in [&direct, &fallback] {
        write_state_entries(store, &entries).unwrap();
        write_state_entries(store, &[]).unwrap();
        assert_eq!(rows(store), entries);
    }
    assert!(old.try_get(&entries[0].0).is_none());
}

#[test]
fn state_batch_rejects_short_and_reserved_keys_before_writing() {
    for key in [
        vec![1, 2, 3],
        StorageKey::create(LEDGER_ID, 1).to_array(),
        StorageKey::create(STATE_SERVICE_ID, 1).to_array(),
    ] {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let entries = [(vec![0; 4], vec![1]), (key, vec![2])];
        assert!(write_state_entries(&store, &entries).is_err());
        assert!(rows(&store).is_empty());
    }
}

#[cfg(feature = "mdbx")]
#[test]
fn mdbx_state_batch_reopens_and_propagates_direct_commit_failure() {
    use neo_storage::StorageError;
    use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore};

    let dir = tempfile::tempdir().unwrap();
    let mut config = MdbxConfig::default();
    config.storage.path = dir.path().to_owned();
    let entries = state_rows();
    let store: Arc<dyn Store> = Arc::new(MdbxStore::open(&config).unwrap());
    write_state_entries(&store, &entries).unwrap();
    drop(store);

    config.storage.read_only = true;
    let store: Arc<dyn Store> = Arc::new(MdbxStore::open(&config).unwrap());
    assert_eq!(rows(&store), entries);
    let err = write_state_entries(&store, &[(entries[1].0.clone(), vec![99])]).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<StorageError>(),
        Some(StorageError::ReadOnly)
    ));
    assert_eq!(rows(&store), entries);
}

fn check_collected_state(store: Arc<dyn Store>) {
    // Neither raw store metadata nor ledger rows belong to the contract trie.
    let mut cache = StoreCache::new(Arc::clone(&store));
    for key in [
        StorageKey::from_bytes(&[1, 2, 3]),
        StorageKey::create(LEDGER_ID, 0xff),
    ] {
        cache
            .try_update(key, StorageItem::from_slice(&[42]))
            .unwrap();
    }
    assert!(collect_state_entries(&cache).is_empty());
    cache.try_commit().unwrap();
    drop(cache);

    for (tip, entries) in [(0, vec![]), (123, state_rows())] {
        write_state_entries(&store, &entries).unwrap();
        // The ordinary rebuild leaves real trie nodes, roots and a cursor in
        // the source, none of which may enter Section 4 or the temporary trie.
        let (expected, _) =
            neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state(&store, tip, false)
                .unwrap();
        let before = rows(&store);
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        let collected = collect_state_entries(&cache);
        assert_eq!(collected, entries);
        assert_eq!(
            compute_state_root(&collected, tip).unwrap(),
            expected.root_hash
        );
        assert_eq!(rows(&store), before);
    }
}

#[test]
fn collected_state_and_root_match_plain_rebuild_with_metadata_and_overlays() {
    check_collected_state(Arc::new(MemoryStore::new()));
    check_collected_state(Arc::new(DeltaRecordingStore::new()));
    check_collected_state(Arc::new(RangeOverlayStore::new(
        MemoryStore::new().snapshot(),
    )));
}

#[cfg(feature = "mdbx")]
#[test]
fn mdbx_collected_state_and_root_match_plain_rebuild_across_tables() {
    use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore};

    let dir = tempfile::tempdir().unwrap();
    let mut config = MdbxConfig::default();
    config.storage.path = dir.path().to_owned();
    check_collected_state(Arc::new(MdbxStore::open(&config).unwrap()));
}

#[test]
fn compute_state_root_propagates_sorted_builder_errors() {
    let mut entries = state_rows();
    entries.swap(0, 1);
    assert!(compute_state_root(&entries, 1).is_err());
    let duplicate = entries[0].clone();
    assert!(compute_state_root(&[duplicate.clone(), duplicate], 1).is_err());
}
