use super::*;
use neo_storage::persistence::DeltaRecordingStore;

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
