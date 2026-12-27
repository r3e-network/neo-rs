use super::*;
use crate::tokens_tracker::checkpoint::UNFINISHED_START_KEY;
use crate::tokens_tracker::{TokensTrackerService, service::NcspBalanceSeed};
use neo_primitives::UInt256;
use neo_storage::persistence::{providers::MemoryStore, store::Store};
use std::{collections::BTreeMap, sync::Arc};

const NETWORK: u32 = 12;
const FULL: &[&str] = &["NEP-17", "NEP-11"];

fn open(store: &Arc<dyn Store>, standards: &[&str]) -> TokensTrackerService {
    TokensTrackerService::new(
        TokensTrackerSettings {
            network: NETWORK,
            enabled_trackers: standards.iter().map(ToString::to_string).collect(),
            ..Default::default()
        },
        store.clone(),
    )
}

#[test]
fn counted_ranges_record_only_known_omissions_and_keep_unrelated_rows() {
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let all = open(&db, FULL);
    let ft = open(&db, &FULL[..1]);
    let hash = UInt256::from([4; 32]);
    let range =
        |first, last| all.commit_external_range(BTreeMap::new(), Some(first), last, Some(hash));
    range(1, 8).unwrap();
    range(2, 9).unwrap();
    range(10, 21).unwrap();
    assert!(range(99, 40).is_err());
    for older in [21, 2] {
        ft.commit_external_deltas_with_tip(BTreeMap::new(), older, Some(hash))
            .unwrap();
    }
    assert_eq!(all.try_required_checkpoint().unwrap().unwrap().height, 21);
    assert!(!db.snapshot().has_record_bytes(KEY));
    // No supplied start, so this may be a complete multi-block batch.
    all.commit_external_deltas_with_tip(BTreeMap::new(), 40, Some(hash))
        .unwrap();
    assert!(all.try_required_checkpoint().is_ok());
    range(42, 55).unwrap();
    let raw = || {
        load(
            db.snapshot().as_ref(),
            NETWORK,
            all.try_persisted_checkpoint().unwrap(),
        )
        .unwrap()
    };
    assert_eq!(raw(), [Some(41); 4]);
    assert!(all.try_required_checkpoint().unwrap_err().contains("41"));
    // A later partial writer advances two slots but never clears the others.
    ft.commit_external_deltas_at(BTreeMap::new(), u32::MAX)
        .unwrap();
    assert_eq!(raw(), [Some(41), Some(u32::MAX), Some(41), Some(u32::MAX)]);
    for key in [KEY, UNFINISHED_START_KEY] {
        for value in [None, Some(vec![0; 36])] {
            let edits = BTreeMap::from([(vec![1], Some(vec![9])), (key.to_vec(), value)]);
            assert!(all.commit_external_deltas(edits).is_err());
            assert!(!db.snapshot().has_record_bytes(&[1]));
        }
    }
    assert!(all.try_required_checkpoint().is_err());
    all.reset_store_after_rollback().unwrap();
    assert_eq!(all.try_required_checkpoint(), Ok(None));
}

#[test]
fn coverage_interrupted_start_survives_failed_ranges_and_cannot_certify_a_legacy_cursor() {
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let all = open(&db, FULL);
    let set_start = |value| {
        let mut view = db.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut view).unwrap();
        writer.put(UNFINISHED_START_KEY.to_vec(), value).unwrap();
        writer.try_commit().unwrap();
    };
    let range = || all.commit_external_range(BTreeMap::new(), Some(4), 7, Some(UInt256::zero()));
    for bad in [vec![], (NETWORK ^ 1).to_be_bytes().to_vec()] {
        set_start(bad.clone());
        assert!(range().is_err());
        assert_eq!(all.try_persisted_checkpoint(), Ok(None));
        assert_eq!(db.snapshot().try_get_bytes(UNFINISHED_START_KEY), Some(bad));
    }
    set_start(NETWORK.to_be_bytes().to_vec());
    range().unwrap();
    assert!(!db.snapshot().has_record_bytes(UNFINISHED_START_KEY));
    assert!(
        all.try_required_checkpoint()
            .unwrap_err()
            .contains("height 3")
    );
    all.reset_store_after_rollback().unwrap();
    all.commit_external_deltas_at(BTreeMap::new(), 7).unwrap();
    set_start(NETWORK.to_be_bytes().to_vec());
    assert!(
        all.try_required_checkpoint()
            .unwrap_err()
            .contains("unfinished")
    );
    let cursor = all.try_persisted_checkpoint().unwrap();
    assert!(matches!(
        Nep17BalanceGap::read(db.snapshot().as_ref(), NETWORK, cursor),
        Some(Nep17BalanceGap::InvalidRecord)
    ));
}

#[test]
fn cutoff_tracks_only_missing_balance_standards_and_is_atomic_with_the_seed() {
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let all = open(&db, FULL);
    let ft = open(&db, &FULL[..1]);
    let hash = UInt256::from([3; 32]);
    let seed = || NcspBalanceSeed::load(db.snapshot().as_ref());
    // A count rejected after staging the cutoff must not publish a gap.
    assert!(
        ft.write_verified_ncsp_cutoff_balances(&[], &[], 9, hash, 50_000_001)
            .is_err()
    );
    assert_eq!(all.try_required_checkpoint(), Ok(None));
    assert!(seed().is_none());
    all.commit_external_deltas_at(BTreeMap::new(), 9).unwrap();
    ft.write_verified_ncsp_cutoff_balances(&[], &[], 9, hash, 0)
        .unwrap();
    assert_eq!(seed().unwrap().holder_hints, 0);
    let cursor = ft.try_required_checkpoint().unwrap().unwrap();
    assert!(cursor.verifies(NETWORK, 9, hash));
    assert_eq!(
        load(db.snapshot().as_ref(), NETWORK, Some(cursor)).unwrap(),
        [None, Some(9), None, None]
    );
    assert!(
        all.try_required_checkpoint()
            .unwrap_err()
            .contains("NEP-11 balances")
    );
    all.commit_external_range(BTreeMap::new(), Some(10), 12, Some(hash))
        .unwrap();
    assert_eq!(seed().unwrap().cutoff_height, 9);
    assert!(all.try_required_checkpoint().is_err());
}

#[test]
fn damaged_records_cannot_look_like_legacy_or_be_replaced_by_a_partial_commit() {
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let all = open(&db, FULL);
    let ft = open(&db, &FULL[..1]);
    let replace = |bytes| {
        let mut view = db.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut view).unwrap();
        writer.put(KEY.to_vec(), bytes).unwrap();
        writer.try_commit().unwrap();
    };
    let payload = |network: u32, encoded: u64| {
        let mut row = network.to_be_bytes().to_vec();
        row.extend(encoded.to_be_bytes().repeat(4));
        row
    };
    replace(payload(NETWORK, 1));
    assert!(all.try_required_checkpoint().is_err());
    all.reset_store_after_rollback().unwrap();
    all.commit_external_deltas_at(BTreeMap::new(), 8).unwrap();
    for bytes in [
        vec![0; 35],
        vec![0; 37],
        payload(NETWORK ^ 1, 1),
        payload(NETWORK, 10),
        payload(NETWORK, u64::MAX),
    ] {
        replace(bytes.clone());
        assert!(all.try_required_checkpoint().is_err());
        assert!(ft.commit_external_deltas_at(BTreeMap::new(), 9).is_err());
        assert_eq!(all.try_persisted_height(), Ok(Some(8)));
        assert_eq!(db.snapshot().try_get_bytes(KEY), Some(bytes));
    }
}

#[test]
fn overlapping_replay_does_not_turn_the_old_prefix_into_a_new_gap() {
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let service = open(&db, FULL);
    service
        .commit_external_deltas_at(BTreeMap::new(), 8)
        .unwrap();
    let mut view = db.try_snapshot().unwrap();
    let writer = Arc::get_mut(&mut view).unwrap();
    let update = |skipped| IndexUpdate::Blocks {
        indexes: Indexes::configured(service.settings()),
        first: Some(4),
        skipped_through: Some(skipped),
    };
    let old = TrackerCheckpoint::load(writer).unwrap();
    update(8).record(writer, NETWORK, old, 10).unwrap();
    assert!(!writer.has_record_bytes(KEY));
    update(9).record(writer, NETWORK, old, 10).unwrap();
    let tip = Some(TrackerCheckpoint {
        height: 10,
        binding: None,
    });
    assert_eq!(load(writer, NETWORK, tip).unwrap(), [Some(9); 4]);
}
