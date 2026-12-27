use super::*;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::{
    SeekDirection, read_only_store::ReadOnlyStoreGeneric, storage::StorageError,
    write_store::WriteStore,
};
use neo_storage::{StorageItem, StorageKey};

/// Forward real reads and writes except for a nominated row or the final commit.
struct FailingSnapshot {
    inner: Arc<dyn StoreSnapshot>,
    fail_commit: bool,
}

const REJECTED_ROW: u8 = 0xee;

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for FailingSnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.inner.try_get(key)
    }

    fn find(
        &self,
        prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        self.inner.find(prefix, direction)
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for FailingSnapshot {
    fn delete(&mut self, key: Vec<u8>) -> Result<(), StorageError> {
        if key.first() == Some(&REJECTED_ROW) {
            return Err(StorageError::CommitFailed("row delete rejected".into()));
        }
        Arc::get_mut(&mut self.inner).unwrap().delete(key)
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), StorageError> {
        if key.first() == Some(&REJECTED_ROW) {
            return Err(StorageError::CommitFailed("row put rejected".into()));
        }
        Arc::get_mut(&mut self.inner).unwrap().put(key, value)
    }
}

impl StoreSnapshot for FailingSnapshot {
    fn store(&self) -> Arc<dyn Store> {
        self.inner.store()
    }

    fn try_commit(&mut self) -> neo_storage::persistence::store_snapshot::SnapshotCommitResult {
        if self.fail_commit {
            return Err(StorageError::CommitFailed(
                "injected tracker commit failure".into(),
            ));
        }
        Arc::get_mut(&mut self.inner).unwrap().try_commit()
    }
}

impl TrackerBase {
    fn fail_snapshot(&mut self, fail_commit: bool) {
        self.snapshot = Some(Arc::new(FailingSnapshot {
            inner: self.snapshot.take().unwrap(),
            fail_commit,
        }));
    }

    pub(in crate::tokens_tracker) fn reject_row_for_test(&mut self, delete: bool) {
        self.fail_snapshot(false);
        let key = UInt160::zero();
        let result = if delete {
            self.delete(REJECTED_ROW, &key)
        } else {
            self.put(REJECTED_ROW, &key, &key)
        };
        assert!(result.is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn tracker_base_commit_propagates_snapshot_try_commit_failure() {
    use neo_storage::persistence::providers::MemoryStore;
    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).unwrap();
    let mut tracker = TrackerBase::new(Arc::new(MemoryStore::new()), 100, true, system);
    tracker.reset_batch();
    tracker.fail_snapshot(true);

    let err = tracker
        .commit()
        .expect_err("tracker commit should propagate snapshot commit failure");

    assert!(
        err.error_message()
            .contains("injected tracker commit failure")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn rejected_row_aborts_the_entire_batch_and_allows_retry() {
    use crate::tokens_tracker::TokensTrackerService;
    use neo_storage::persistence::providers::MemoryStore;

    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).unwrap();
    let block = |height| {
        let mut b = Block::new();
        b.header.set_index(height);
        b
    };
    for delete in [false, true] {
        let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut tracker = TrackerBase::new(db.clone(), 100, true, system.clone())
            .with_retention_blocks(Some(2), 0xe9);
        let account = UInt160::from([3; 20]);
        let key = TrackerBase::key(0xe8, &account).unwrap();
        let reopen = || {
            let svc = TokensTrackerService::new(Default::default(), db.clone());
            svc.try_persisted_checkpoint().unwrap().unwrap()
        };
        tracker.reset_batch();
        tracker.begin_block(&block(9));
        tracker.put(0xe8, &account, &account).unwrap();
        tracker.commit().unwrap();
        tracker.reset_batch();
        tracker.begin_block(&block(10));
        tracker.delete(0xe8, &account).unwrap();
        tracker.reject_row_for_test(delete);
        tracker.finalize_block_retention();
        tracker.begin_block(&block(11));
        tracker.put(0xe8, &account, &UInt160::zero()).unwrap();
        tracker.reject_row_for_test(!delete);
        tracker.finalize_block_retention();
        let err = tracker.commit().unwrap_err();
        let expected = if delete {
            "row delete rejected"
        } else {
            "row put rejected"
        };
        assert!(err.error_message().contains(expected), "{err:?}");
        assert!(!tracker.has_open_snapshot());
        assert_eq!(db.snapshot().try_get_bytes(&key), Some(account.to_bytes()));
        assert!(reopen().verifies(system.settings().network, 9, block(9).hash()));

        tracker.reset_batch();
        tracker.begin_block(&block(10));
        tracker.delete(0xe8, &account).unwrap();
        tracker.begin_block(&block(11));
        tracker.put(0xe8, &account, &UInt160::zero()).unwrap();
        tracker.commit().unwrap();
        assert_eq!(db.snapshot().try_get_bytes(&key), Some(vec![0; 20]));
        assert!(reopen().verifies(system.settings().network, 11, block(11).hash()));
    }
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn tracker_keeps_settings_but_does_not_own_the_node() {
    use neo_execution::GasToken;
    use neo_storage::persistence::providers::MemoryStore;

    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let magic = settings.network;
    let system = NeoSystem::new(settings, None, None).unwrap();
    let watch = Arc::downgrade(&system);
    let snapshot = system
        .try_read_snapshot()
        .unwrap()
        .data_cache()
        .clone_cache();
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut tracker = TrackerBase::new(db.clone(), 100, true, system.clone());
    assert!(Arc::ptr_eq(&tracker.neo_system.upgrade().unwrap(), &system));

    system.shutdown().await.unwrap();
    assert!(watch.upgrade().is_none());

    let gas = GasToken::contract_hash();
    let engine = tracker
        .call_contract(
            &snapshot,
            None,
            gas,
            100_000_000,
            &[ContractCall {
                method: "symbol",
                args: vec![],
            }],
        )
        .unwrap();
    assert_eq!(engine.protocol_settings().network, magic);
    assert_eq!(
        engine.result_stack().peek(0).unwrap().as_bytes().unwrap(),
        b"GAS"
    );

    tracker.reset_batch();
    tracker.put(1, &gas, &gas).unwrap();
    tracker.commit().unwrap();
    let key = TrackerBase::key(1, &gas).unwrap();
    let value = ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::try_get(db.snapshot().as_ref(), &key);
    assert_eq!(value.unwrap(), gas.to_array());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn retention_prunes_pending_pages_in_one_snapshot_including_empty_tail() {
    use super::super::nep_17::Nep17TransferKey;
    use neo_storage::persistence::providers::MemoryStore;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).unwrap();
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let views = Arc::new(AtomicUsize::new(0));
    let counter = views.clone();
    db.on_new_snapshot(Box::new(move |_, _| {
        counter.fetch_add(1, Ordering::Relaxed);
    }));
    let mut tracker = TrackerBase::new(db.clone(), 100, true, system.clone())
        .with_retention_blocks(Some(2), 0xe9);
    let record = TransferRecord {
        asset: UInt160::from([1; 20]),
        from: UInt160::from([2; 20]),
        to: UInt160::from([3; 20]),
        token_id: None,
        amount: BigInt::from(10),
    };
    tracker.reset_batch();
    for height in 0..=130 {
        let mut block = Block::new();
        block.header.set_index(height);
        block.header.set_timestamp(u64::from(height));
        tracker.begin_block(&block);
        if height < 130 {
            let mut index = 0;
            tracker.record_block_or_transaction_transfer(
                None,
                0xe9,
                0xea,
                &record,
                &mut index,
                |user, time, index| Nep17TransferKey::new(user, time, record.asset, index),
            );
        }
        tracker.finalize_block_retention();
    }
    tracker.commit().unwrap();
    assert_eq!(views.load(Ordering::Relaxed), 1);
    let view = db.try_snapshot().unwrap();
    for tag in [0xe9, 0xea] {
        let rows = view.seek_limited_bytes(Some(&[tag]), None, SeekDirection::Forward, 2);
        assert_eq!(rows.len(), 1);
        let value =
            TokenTransfer::deserialize(&mut neo_primitives::codec::MemoryReader::new(&rows[0].1))
                .unwrap();
        assert_eq!(value.block_index, 129);
    }
    let markers = view.seek_limited_bytes(
        Some(&[TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX]),
        None,
        SeekDirection::Forward,
        2,
    );
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].0, TrackerBase::history_index_key(129, 0xe9));
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_tracker_per_account_cap_composes_with_retention_and_matches_delta_replay() {
    use crate::tokens_tracker::trackers::nep_17::nep17_transfer_key::Nep17TransferKey;
    use crate::tokens_tracker::{TokensTrackerService, TokensTrackerSettings};
    use neo_storage::persistence::DeltaRecordingStore;
    use neo_storage::persistence::providers::MemoryStore;

    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    let live_db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let replay_db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let delta_store = Arc::new(DeltaRecordingStore::new());

    let mut live_tracker = TrackerBase::new(Arc::clone(&live_db), 100, true, Arc::clone(&system))
        .with_retention_blocks(Some(10), 0xe9)
        .with_max_transfers_per_account(Some(4));
    let mut replay_tracker = TrackerBase::new(
        Arc::clone(&delta_store) as Arc<dyn Store>,
        100,
        true,
        Arc::clone(&system),
    )
    .with_retention_blocks(Some(10), 0xe9)
    .with_max_transfers_per_account(Some(4));

    let record = TransferRecord {
        asset: UInt160::from([0xaa; 20]),
        from: UInt160::from([0x11; 20]),
        to: UInt160::from([0x22; 20]),
        token_id: None,
        amount: BigInt::from(50),
    };

    // 15 blocks -> retention window (10) keeps heights 6..=15; per-account cap (4)
    // tightens each direction further down to the 4 newest heights 12..=15!
    live_tracker.reset_batch();
    replay_tracker.reset_batch();
    for height in 1..=15u32 {
        let mut block = Block::new();
        block.header.set_index(height);
        block.header.set_timestamp(u64::from(height) * 1_000);
        for tracker in [&mut live_tracker, &mut replay_tracker] {
            tracker.begin_block(&block);
            let mut idx = 0u32;
            tracker.record_block_or_transaction_transfer(
                None,
                0xe9,
                0xea,
                &record,
                &mut idx,
                |user, ts, i| Nep17TransferKey::new(user, ts, record.asset, i),
            );
            tracker.finalize_block_retention();
        }
    }
    live_tracker.commit().unwrap();
    replay_tracker.commit().unwrap();

    let deltas = delta_store.take_deltas();
    let replay_service = TokensTrackerService::new(
        TokensTrackerSettings {
            enabled_trackers: vec!["NEP-17".into()],
            track_history: true,
            retention_blocks: Some(10),
            max_transfers_per_account: Some(4),
            ..Default::default()
        },
        Arc::clone(&replay_db),
    );
    replay_service
        .commit_external_deltas_at(deltas, 15)
        .unwrap();

    let live_snap = live_db.try_snapshot().unwrap();
    let replay_snap = replay_db.try_snapshot().unwrap();
    for prefix in [0xe9u8, 0xeau8] {
        let live_rows =
            live_snap.seek_limited_bytes(Some(&[prefix]), None, SeekDirection::Forward, 32);
        let replay_rows =
            replay_snap.seek_limited_bytes(Some(&[prefix]), None, SeekDirection::Forward, 32);
        assert_eq!(live_rows.len(), 4);
        assert_eq!(live_rows, replay_rows);
        let heights: Vec<u32> = live_rows
            .iter()
            .map(|(_, v)| {
                TokenTransfer::deserialize(&mut neo_primitives::codec::MemoryReader::new(v))
                    .unwrap()
                    .block_index
            })
            .collect();
        assert_eq!(heights, vec![12, 13, 14, 15]);
    }
    system.shutdown().await.unwrap();
}

#[test]
fn retention_continues_past_retired_pages_and_rechecks_repaired_rows() {
    use neo_storage::persistence::providers::MemoryStore;

    for (active, retired) in [(0xe9, 0xf9), (0xf9, 0xe9)] {
        let store = MemoryStore::new();
        let mut seed = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut seed).unwrap();
        for height in 0..=132 {
            writer
                .put(
                    TrackerBase::history_index_key(height, retired),
                    vec![0; 1024],
                )
                .unwrap();
        }
        let expired = TrackerBase::history_index_key(1, active);
        let damaged = TrackerBase::history_index_key(3, active);
        let recent = TrackerBase::history_index_key(133, active);
        // An empty marker is valid. A partial key length is not.
        writer.put(expired.clone(), vec![]).unwrap();
        writer.put(damaged.clone(), vec![0; 3]).unwrap();
        writer.put(recent.clone(), vec![]).unwrap();
        writer.try_commit().unwrap();
        drop(seed);

        let prune = |cutoff| {
            let mut view = store.try_snapshot().unwrap();
            let writer = Arc::get_mut(&mut view).unwrap();
            let changed = TrackerBase::prune_history(writer, cutoff, |tag| tag == active).unwrap();
            writer.try_commit().unwrap();
            changed
        };
        assert!(prune(132));
        assert!(!prune(132));
        let pinned = store.try_snapshot().unwrap();
        assert!(!pinned.has_record_bytes(&expired));
        assert_eq!(pinned.try_get_bytes(&damaged), Some(vec![0; 3]));
        assert!(pinned.has_record_bytes(&recent));

        let mut repair = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut repair).unwrap();
        writer.put(expired.clone(), vec![]).unwrap();
        writer.put(damaged.clone(), vec![]).unwrap();
        writer.try_commit().unwrap();
        drop(repair);
        assert!(prune(1));
        assert!(prune(132));
        let view = store.try_snapshot().unwrap();
        assert!(!view.has_record_bytes(&expired));
        assert!(!view.has_record_bytes(&damaged));
        assert!(view.has_record_bytes(&recent));
        assert!(pinned.has_record_bytes(&damaged));
        for height in 0..=132 {
            assert!(view.has_record_bytes(&TrackerBase::history_index_key(height, retired)));
        }
    }
}

#[test]
fn external_retention_isolates_invalid_markers_other_standards_and_balances() {
    use crate::tokens_tracker::{TokenTransferKey, TokensTrackerService, TokensTrackerSettings};
    use neo_storage::persistence::providers::MemoryStore;
    use std::collections::BTreeMap;

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let service = TokensTrackerService::new(
        TokensTrackerSettings {
            retention_blocks: Some(2),
            enabled_trackers: vec!["NEP-17".into()],
            ..Default::default()
        },
        store.clone(),
    );
    let key = |tag, height| {
        TrackerBase::key(
            tag,
            &TokenTransferKey {
                timestamp_ms: height,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let balance = vec![0xe8; 41];
    let other = TrackerBase::history_index_key(0, 0xf9);
    let reused = TrackerBase::history_index_key(0, 0xe9);
    let damaged = TrackerBase::history_index_key(1, 0xe9);
    let expired = TrackerBase::history_index_key(2, 0xe9);
    let current = TrackerBase::history_index_key(3, 0xe9);
    let mut batch = BTreeMap::new();
    for height in 0..=3u32 {
        let data = TokenTransfer {
            block_index: height,
            ..Default::default()
        }
        .to_array()
        .unwrap();
        batch.insert(key(0xe9, u64::from(height)), Some(data));
    }
    batch.insert(balance.clone(), Some(vec![1]));
    batch.insert(
        reused.clone(),
        Some(TrackerBase::encode_key_list(&[key(0xe9, 3)])),
    );
    batch.insert(
        other.clone(),
        Some(TrackerBase::encode_key_list(&[key(0xe9, 0)])),
    );
    batch.insert(
        damaged.clone(),
        Some(TrackerBase::encode_key_list(&[
            key(0xe9, 1),
            balance.clone(),
        ])),
    );
    batch.insert(
        expired.clone(),
        Some(TrackerBase::encode_key_list(&[key(0xe9, 2)])),
    );
    batch.insert(
        current.clone(),
        Some(TrackerBase::encode_key_list(&[key(0xe9, 3)])),
    );
    service.commit_external_deltas(batch).unwrap();
    service
        .commit_external_deltas_at(BTreeMap::new(), 4)
        .unwrap();
    let view = store.try_snapshot().unwrap();
    for preserved in [
        balance,
        other,
        reused,
        damaged,
        current,
        key(0xe9, 0),
        key(0xe9, 1),
        key(0xe9, 3),
    ] {
        assert!(view.try_get_bytes(&preserved).is_some());
    }
    for removed in [expired, key(0xe9, 2)] {
        assert!(view.try_get_bytes(&removed).is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn retention_marker_error_aborts_only_the_current_batch() {
    use neo_storage::persistence::providers::MemoryStore;
    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).unwrap();
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut tracker = TrackerBase::new(db.clone(), 100, true, system.clone())
        .with_retention_blocks(Some(2), 0xe9);
    tracker.reset_batch();
    tracker.begin_block(&Block::new());
    let user = UInt160::from([3; 20]);
    tracker.put(0xe8, &user, &user).unwrap();
    let shared = tracker.snapshot.clone();
    tracker.recorded_history_keys.push(vec![0xe9; 53]);
    tracker.finalize_block_retention();
    drop(shared);
    tracker.finalize_block_retention();
    assert!(tracker.commit().is_err());
    let key = TrackerBase::key(0xe8, &user).unwrap();
    assert!(db.snapshot().try_get_bytes(&key).is_none());
    tracker.reset_batch();
    tracker.put(0xe8, &user, &user).unwrap();
    tracker.commit().unwrap();
    assert!(db.snapshot().try_get_bytes(&key).is_some());
    system.shutdown().await.unwrap();
}

fn balance_of_script(asset: &UInt160, caller: [u8; 20]) -> Vec<u8> {
    TrackerBase::call_script(
        asset,
        &[ContractCall {
            method: "balanceOf",
            args: vec![caller.to_vec()],
        }],
    )
    .expect("balanceOf script")
}

/// Pins the exact script the trackers execute against token contracts, so a
/// change to the emitter cannot silently alter the queries.
#[test]
fn call_script_emits_one_packed_contract_call() {
    let asset = UInt160::zero();
    let script = balance_of_script(&asset, [0xAA; 20]);

    let mut expected = vec![OpCode::PUSHDATA1.byte(), 20];
    expected.extend_from_slice(&[0xAA; 20]);
    expected.push(OpCode::PUSH1.byte());
    expected.push(OpCode::PACK.byte());
    expected.push(OpCode::PUSH5.byte());
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(b"balanceOf".len() as u8);
    expected.extend_from_slice(b"balanceOf");
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(20);
    expected.extend_from_slice(&asset.to_bytes());
    expected.push(OpCode::SYSCALL.byte());
    expected.extend_from_slice(&neo_vm::interop_hash("System.Contract.Call").to_le_bytes());

    assert_eq!(script, expected);
}

#[test]
fn call_script_chains_calls_in_order() {
    let asset = UInt160::zero();
    let first = balance_of_script(&asset, [0xAA; 20]);
    let second = balance_of_script(&asset, [0xBB; 20]);
    let both = TrackerBase::call_script(
        &asset,
        &[
            ContractCall {
                method: "balanceOf",
                args: vec![vec![0xAA; 20]],
            },
            ContractCall {
                method: "balanceOf",
                args: vec![vec![0xBB; 20]],
            },
        ],
    )
    .expect("chained balanceOf script");

    assert_eq!(both, [first, second].concat());
}

#[test]
fn call_script_pushes_multiple_args_in_reverse_order() {
    let asset = UInt160::zero();
    let owner = vec![0xAA; 20];
    let token_id = vec![0xBB; 4];
    let script = TrackerBase::call_script(
        &asset,
        &[ContractCall {
            method: "balanceOf",
            args: vec![owner.clone(), token_id.clone()],
        }],
    )
    .expect("divisible balanceOf script");

    let mut expected = vec![OpCode::PUSHDATA1.byte(), 4];
    expected.extend_from_slice(&token_id);
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(20);
    expected.extend_from_slice(&owner);
    expected.push(OpCode::PUSH2.byte());
    expected.push(OpCode::PACK.byte());
    expected.push(OpCode::PUSH5.byte());
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(b"balanceOf".len() as u8);
    expected.extend_from_slice(b"balanceOf");
    expected.push(OpCode::PUSHDATA1.byte());
    expected.push(20);
    expected.extend_from_slice(&asset.to_bytes());
    expected.push(OpCode::SYSCALL.byte());
    expected.extend_from_slice(&neo_vm::interop_hash("System.Contract.Call").to_le_bytes());

    assert_eq!(script, expected);
}

#[test]
fn transfer_records_preserve_null_and_exact_arity() {
    let asset = UInt160::from([3; 20]);
    let mut fields = vec![
        StackItem::null(),
        StackItem::from_byte_string(vec![0; 20]),
        StackItem::from_byte_string(vec![0xff; 32]),
    ];
    let parse = |fields: &[StackItem]| TrackerBase::get_transfer_record(&asset, fields);
    let record = parse(&fields).unwrap();
    assert_eq!(record.amount, BigInt::from(-1));
    assert_eq!(record.to, UInt160::zero());
    assert_eq!(record.token_id, None);
    fields[1] = StackItem::null();
    assert!(parse(&fields).is_none());
    for len in [19, 21] {
        fields[1] = StackItem::from_byte_string(vec![1; len]);
        assert!(parse(&fields).is_none());
    }
    fields[1] = StackItem::from_byte_string(vec![1; 20]);
    fields[2] = StackItem::from_byte_string(vec![1; 33]);
    assert!(parse(&fields).is_none());
    fields[2] = StackItem::from_int(1);
    fields.push(StackItem::from_byte_string(Vec::new()));
    assert_eq!(parse(&fields).unwrap().token_id, Some(Vec::new()));
    for _ in 5..=7 {
        fields.push(StackItem::null());
        assert!(parse(&fields).is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn transfer_visitors_observe_replaced_missing_and_recovered_contracts() {
    use neo_execution::{GasToken, NeoToken};
    use neo_vm::NotifyEventArgs;

    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).unwrap();
    let view = system.try_read_snapshot().unwrap();
    let snapshot = view.data_cache().clone_cache();
    let gas = GasToken::contract_hash();
    let neo = NeoToken::contract_hash();
    let key = StorageKey::create_with_uint160(
        ContractManagement::ID,
        neo_execution::native::contract_management::PREFIX_CONTRACT,
        &gas,
    );
    let original = snapshot.get(&key).unwrap();
    let mut state = ContractManagement::deserialize_contract_state(original.value()).unwrap();
    state.manifest.supported_standards.clear();
    let unsupported = StorageItem::from_bytes(state.to_array().unwrap());
    let decoded = ContractManagement::deserialize_contract_state(unsupported.value()).unwrap();
    assert!(!decoded.manifest.supports_standard("NEP-17"));

    let notifications = [gas, gas, neo, gas, neo, gas, neo, gas, gas]
        .into_iter()
        .map(|asset| {
            NotifyEventArgs::new_with_optional_container(
                None,
                asset,
                "Transfer",
                vec![
                    StackItem::null(),
                    StackItem::from_byte_string(vec![1; 20]),
                    StackItem::from_int(1),
                ],
            )
        })
        .collect();
    let app = ApplicationExecuted::new(
        None,
        TriggerType::PostPersist,
        VmState::HALT,
        None,
        0,
        Vec::new(),
        notifications,
        Vec::new(),
    );
    let mut seen = Vec::new();
    TrackerBase::for_each_transfer(&snapshot, &[app], "NEP-17", 3, |record, _, index| {
        seen.push(record.asset);
        *index += 1;
        match *index {
            1 => snapshot.update(key.clone(), unsupported.clone()),
            2 => snapshot.update(key.clone(), StorageItem::from_bytes(vec![0xff])),
            3 => snapshot.delete(&key),
            4 => snapshot.update(key.clone(), original.clone()),
            _ => {}
        }
    });
    assert_eq!(seen, [gas, neo, neo, neo, gas, gas]);
}

#[test]
fn prefixed_tracker_keys_match_the_original_serialized_bytes() {
    use crate::tokens_tracker::{
        Nep11BalanceKey, Nep11TransferKey, Nep17BalanceKey, Nep17TransferKey,
    };
    fn check<K: Serializable>(prefix: u8, key: K) {
        let mut expected = vec![prefix];
        expected.extend_from_slice(&key.to_array().unwrap());
        assert_eq!(TrackerBase::key(prefix, &key).unwrap(), expected);
    }
    let user = UInt160::from([0x48; 20]);
    let asset = UInt160::from([0xc7; 20]);
    check(0xe8, Nep17BalanceKey::new(user, asset));
    check(0xe9, Nep17TransferKey::new(user, u64::MAX, asset, u32::MAX));
    for size in [0, 1, 64, 252, 253] {
        let token = vec![0x80; size];
        check(0xf8, Nep11BalanceKey::new(user, asset, token.clone()));
        check(0xfa, Nep11TransferKey::new(user, 1, asset, token, 2));
    }
}

fn native_transfers(assets: &[UInt160], users: &[UInt160], state: VmState) -> ApplicationExecuted {
    let mut events = Vec::new();
    for asset in assets {
        for user in users {
            events.push(neo_vm::NotifyEventArgs::new_with_optional_container(
                None,
                *asset,
                "Transfer",
                vec![
                    StackItem::null(),
                    StackItem::from_byte_string(user.to_bytes()),
                    StackItem::from_int(0),
                ],
            ));
        }
    }
    ApplicationExecuted::new(
        None,
        TriggerType::PostPersist,
        state,
        None,
        0,
        Vec::new(),
        events,
        Vec::new(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_transfers_keep_last_good_balance_on_malformed_accounts() {
    use crate::tokens_tracker::{Nep17BalanceKey, find_prefix};
    use neo_execution::native::{GasToken, NeoToken, fungible_token::PREFIX_ACCOUNT};
    use neo_storage::persistence::providers::MemoryStore;

    let system = crate::test_support::test_system();
    let view = system.context().store_snapshot_cache();
    let state = view.data_cache();
    let user = UInt160::from([0x71; 20]);
    for (id, asset, mut row, bad) in [
        (
            GasToken::ID,
            GasToken::contract_hash(),
            vec![0x41, 1, 0x21, 1, 8],
            vec![0x41, 1, 0x30, 1, 17],
        ),
        (
            NeoToken::ID,
            NeoToken::contract_hash(),
            vec![0x41, 4, 0x21, 1, 8, 0x21, 1, 1, 0, 0x21, 1, 5],
            vec![0x41, 4, 0x21, 1, 17, 0x21, 1, 0xff, 0, 0x21, 1, 5],
        ),
    ] {
        let key = StorageKey::create_with_uint160(id, PREFIX_ACCOUNT, &user);
        let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut tracker = Nep17Tracker::new(db.clone(), 10, true, system.clone());
        let app = native_transfers(&[asset], &[user], VmState::HALT);
        let mut persist = |height| {
            let mut block = Block::new();
            block.header.set_index(height);
            block.header.set_timestamp(height.into());
            tracker.reset_batch();
            tracker.on_persist(&block, state, std::slice::from_ref(&app));
            tracker.commit().unwrap();
            let rows =
                find_prefix::<Nep17BalanceKey, TokenBalance>(db.as_ref(), &[0xe8], 2).unwrap();
            rows.into_iter()
                .map(|(_, v)| (v.balance, v.last_updated_block))
                .collect::<Vec<_>>()
        };
        state
            .try_add(key.clone(), StorageItem::from_bytes(row.clone()))
            .unwrap();
        assert_eq!(persist(1), [(8.into(), 1)]);
        let unresolved = || Nep17Tracker::has_unresolved_balance(db.snapshot().as_ref(), &user);
        assert!(!unresolved());
        // Buffer amount / negative NEO height faults in v3.11.6. A failed read
        // must neither overwrite the prior row nor drop transfer history.
        state
            .try_update(key.clone(), StorageItem::from_bytes(bad))
            .unwrap();
        assert_eq!(persist(2), [(8.into(), 1)]);
        assert!(unresolved());
        assert_eq!(
            db.snapshot()
                .seek_limited_bytes(Some(&[0xea]), None, SeekDirection::Forward, 3)
                .len(),
            2
        );
        row[4] = 0;
        state
            .try_update(key.clone(), StorageItem::from_bytes(row.clone()))
            .unwrap();
        assert!(persist(3).is_empty());
        assert!(!unresolved());
        row[4] = 12;
        state
            .try_update(key.clone(), StorageItem::from_bytes(row))
            .unwrap();
        assert_eq!(persist(4), [(12.into(), 4)]);
        state.try_delete(&key).unwrap();
        assert!(persist(5).is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn unresolved_nep17_balances_survive_history_pruning_until_rebuild() {
    use crate::tokens_tracker::TokensTrackerService;
    use neo_execution::native::GasToken;
    use neo_storage::persistence::providers::MemoryStore;

    let system = crate::test_support::test_system();
    let view = system.context().store_snapshot_cache();
    let state = view.data_cache();
    let user = UInt160::from([0x94; 20]);
    let asset = GasToken::contract_hash();
    let blocked = StorageKey::create_with_uint160(
        PolicyContract::ID,
        PolicyContract::PREFIX_BLOCKED_ACCOUNT,
        &asset,
    );
    state
        .try_add(blocked.clone(), StorageItem::from_bytes(Vec::new()))
        .unwrap();
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut tracker = Nep17Tracker::with_retention(db.clone(), 10, true, Some(1), system.clone());
    let unresolved = || Nep17Tracker::has_unresolved_balance(db.snapshot().as_ref(), &user);
    let received = || {
        db.snapshot().seek_limited_bytes(
            Some(&[Nep17Tracker::rpc_prefixes().2]),
            None,
            SeekDirection::Forward,
            1,
        )
    };
    let app = native_transfers(&[asset], &[user], VmState::HALT);
    let mut block = Block::new();
    block.header.set_index(1);
    tracker.reset_batch();
    tracker.on_persist(&block, state, std::slice::from_ref(&app));
    tracker.commit().unwrap();
    assert!(unresolved());
    assert_eq!(received().len(), 1);

    // Losing the transfer to retention cannot repair the corresponding balance.
    block.header.set_index(2);
    tracker.reset_batch();
    tracker.on_persist(&block, state, &[]);
    tracker.commit().unwrap();
    assert!(received().is_empty());
    assert!(unresolved());

    // A staged repair that fails to commit cannot clear the marker.
    state.try_delete(&blocked).unwrap();
    block.header.set_index(3);
    tracker.reset_batch();
    tracker.on_persist(&block, state, &[app]);
    tracker.base_mut().fail_snapshot(true);
    assert!(tracker.commit().is_err());
    assert!(unresolved());
    drop(tracker);
    let service = TokensTrackerService::new(Default::default(), db.clone());
    assert_eq!(
        service.try_persisted_checkpoint().unwrap().unwrap().height,
        2
    );
    service.reset_store_after_rollback().unwrap();
    assert!(!unresolved());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn unresolved_nep17_marker_write_failures_abort_the_batch_and_allow_retry() {
    use neo_storage::persistence::providers::MemoryStore;

    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut tracker = TrackerBase::new(db.clone(), 10, false, crate::test_support::test_system());
    let key = [REJECTED_ROW, 1];
    for (height, unresolved) in [(1, true), (2, false)] {
        let mut block = Block::new();
        block.header.set_index(height);
        for reject in [true, false] {
            tracker.reset_batch();
            tracker.begin_block(&block);
            if reject {
                tracker.fail_snapshot(false);
            }
            tracker.update_balance_marker(&key, unresolved);
            let result = tracker.commit();
            if reject {
                assert!(result.unwrap_err().error_message().contains("rejected"));
                assert_eq!(db.snapshot().has_record_bytes(&key), !unresolved);
            } else {
                result.unwrap();
                assert_eq!(db.snapshot().has_record_bytes(&key), unresolved);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_balances_require_a_readable_clock_and_unblocked_asset_per_block() {
    use crate::tokens_tracker::{Nep17BalanceKey, find_prefix};
    use neo_execution::native::{GasToken, NeoToken, fungible_token::PREFIX_ACCOUNT};
    use neo_storage::persistence::providers::MemoryStore;

    let system = crate::test_support::test_system();
    let view = system.context().store_snapshot_cache();
    let state = view.data_cache();
    let user = UInt160::from([0x72; 20]);
    let gas = GasToken::contract_hash();
    let neo = NeoToken::contract_hash();
    let app = native_transfers(&[gas, neo], &[user], VmState::HALT);
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut tracker = Nep17Tracker::new(db.clone(), 10, false, system.clone());
    let mut persist = |height| {
        let mut block = Block::new();
        block.header.set_index(height);
        tracker.reset_batch();
        tracker.on_persist(&block, state, std::slice::from_ref(&app));
        tracker.commit().unwrap();
        let rows = find_prefix::<Nep17BalanceKey, TokenBalance>(db.as_ref(), &[0xe8], 2).unwrap();
        [gas, neo].map(|a| {
            rows.iter()
                .find(|(k, _)| k.asset_script_hash == a)
                .unwrap()
                .1
                .last_updated_block
        })
    };
    for id in [GasToken::ID, NeoToken::ID] {
        state
            .try_add(
                StorageKey::create_with_uint160(id, PREFIX_ACCOUNT, &user),
                StorageItem::from_bytes(vec![0x41, 4, 0x21, 1, 7, 0x21, 1, 0, 0, 0x21, 1, 0]),
            )
            .unwrap();
    }
    assert_eq!(persist(1), [1, 1]);
    let blocked = StorageKey::create_with_uint160(
        PolicyContract::ID,
        PolicyContract::PREFIX_BLOCKED_ACCOUNT,
        &gas,
    );
    state
        .try_add(blocked.clone(), StorageItem::from_bytes(Vec::new()))
        .unwrap();
    assert_eq!(persist(2), [1, 2]);
    state.try_delete(&blocked).unwrap();
    let ms = StorageKey::create(PolicyContract::ID, 21);
    state
        .try_update(ms.clone(), StorageItem::from_bytes(vec![0xff]))
        .unwrap();
    assert_eq!(persist(3), [1, 2]);
    state
        .try_update(ms, StorageItem::from_bytes(vec![20]))
        .unwrap();
    let tip = StorageKey::create(LedgerContract::ID, PREFIX_CURRENT_BLOCK);
    let header = StorageKey::create_with_uint256(
        LedgerContract::ID,
        PREFIX_BLOCK,
        &system.genesis_block().hash(),
    );
    for key in [tip, header] {
        let item = state.get(&key).unwrap();
        state.try_delete(&key).unwrap();
        assert_eq!(persist(4), [1, 2]);
        state.try_add(key, item).unwrap();
    }
    assert_eq!(persist(5), [5, 5]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_checks_are_lazy_and_shared_only_within_one_tracker_pass() {
    use neo_execution::native::{GasToken, NeoToken, fungible_token::PREFIX_ACCOUNT};
    use neo_storage::persistence::{StorageAccessObserver, providers::MemoryStore};
    #[derive(Default)]
    struct Reads(Mutex<Vec<(i32, u8)>>);
    impl StorageAccessObserver for Reads {
        fn on_read(&self, key: &StorageKey, _: bool) {
            self.0.lock().push((key.id, key.key()[0]));
        }
        fn on_write(&self, _: &StorageKey) {}
        fn on_find(&self, _: Option<&StorageKey>, _: &[StorageKey]) {}
    }
    let system = crate::test_support::test_system();
    let view = system.context().store_snapshot_cache();
    let state = view.data_cache();
    let mut block = Block::new();
    block.header.set_index(1);
    // Empty-block sync can stage the new tip for commit only. The visible
    // genesis header is sufficient for native balance availability.
    let ledger = LedgerContract::new();
    let hash = block.hash();
    let (index, header) = ledger
        .encode_empty_block_raw_entries(&block.header, &hash)
        .unwrap();
    let tip = ledger.encode_current_block_raw_entry(&hash, 1).unwrap();
    state
        .stage_commit_only_raw_writes_iter([index, header, tip].into_iter())
        .unwrap();
    let reads = Arc::new(Reads::default());
    state.set_access_observer(Some(reads.clone()));
    let mut tracker = Nep17Tracker::new(Arc::new(MemoryStore::new()), 10, false, system);
    let assets = [GasToken::contract_hash(), NeoToken::contract_hash()];
    let users: Vec<_> = (1..=64).map(|i| UInt160::from([i; 20])).collect();
    for (state_flag, users) in [(VmState::FAULT, &users[..]), (VmState::HALT, &[][..])] {
        tracker.reset_batch();
        tracker.on_persist(
            &block,
            state,
            &[native_transfers(&assets, users, state_flag)],
        );
        tracker.commit().unwrap();
        assert!(reads.0.lock().is_empty());
    }
    tracker.reset_batch();
    tracker.on_persist(
        &block,
        state,
        &[native_transfers(&assets, &users, VmState::HALT)],
    );
    tracker.commit().unwrap();
    let observed = reads.0.lock();
    for (id, prefix, count) in [
        (LedgerContract::ID, PREFIX_CURRENT_BLOCK, 1),
        (LedgerContract::ID, PREFIX_BLOCK, 1),
        (PolicyContract::ID, 21, 1),
        (PolicyContract::ID, 15, 2),
        (GasToken::ID, PREFIX_ACCOUNT, 64),
        (NeoToken::ID, PREFIX_ACCOUNT, 64),
    ] {
        assert_eq!(
            observed.iter().filter(|k| **k == (id, prefix)).count(),
            count,
            "{id} {prefix}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn contract_balances_use_pending_snapshot_clock_for_both_standards() {
    use crate::test_support::{store_contract_state, test_system};
    use crate::tokens_tracker::{Nep11BalanceKey, Nep17BalanceKey, find_prefix};
    use neo_execution::contract_state::{ContractState, NefFile};
    use neo_execution::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
    };
    use neo_primitives::ContractParameterType;
    use neo_storage::persistence::providers::MemoryStore;
    use neo_vm::NotifyEventArgs;

    let system = test_system();
    let previous = system.context().genesis_block();
    let mut block = Block::new();
    block.header.set_index(1);
    block.header.set_timestamp(previous.timestamp() + 15_000);
    for (id, standard) in [(31, "NEP-11"), (32, "NEP-17")] {
        let owner = UInt160::from([0x12; 20]);
        let mut fields = vec![
            StackItem::null(),
            StackItem::from_byte_string(owner.to_bytes()),
            StackItem::from_int(1),
        ];
        let mut args = vec![
            ContractParameterDefinition::new("owner".to_string(), ContractParameterType::Hash160)
                .unwrap(),
        ];
        if standard == "NEP-11" {
            args.push(
                ContractParameterDefinition::new(
                    "tokenId".to_string(),
                    ContractParameterType::ByteArray,
                )
                .unwrap(),
            );
            fields.push(StackItem::from_byte_string(vec![1]));
        }
        let mut script = ScriptBuilder::new();
        for _ in &args {
            script.emit_opcode(OpCode::DROP);
        }
        script.emit_syscall("System.Runtime.GetTime").unwrap();
        script.emit_opcode(OpCode::RET);
        let nef = NefFile::new(standard.to_string(), script.to_array());
        let mut manifest = ContractManifest::new(standard.to_string());
        manifest.supported_standards.push(standard.into());
        let method = ContractMethodDescriptor::new(
            "balanceOf".to_string(),
            args,
            ContractParameterType::Integer,
            0,
            true,
        )
        .unwrap();
        manifest.abi = ContractAbi::new(vec![method], Vec::new());
        let asset = ContractState::calculate_hash(&UInt160::zero(), nef.checksum, &manifest.name);
        let contract = ContractState::new(id, asset, nef, manifest);
        store_contract_state(&mut system.context().store_snapshot_cache(), &contract);
        let app = ApplicationExecuted::new(
            None,
            TriggerType::PostPersist,
            VmState::HALT,
            None,
            0,
            Vec::new(),
            vec![NotifyEventArgs::new_with_optional_container(
                None, asset, "Transfer", fields,
            )],
            Vec::new(),
        );
        let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut tracker: Box<dyn Tracker> = if standard == "NEP-11" {
            Box::new(Nep11Tracker::new(db.clone(), 100, false, system.clone()))
        } else {
            Box::new(Nep17Tracker::new(db.clone(), 100, false, system.clone()))
        };
        let mut state = system.context().store_snapshot_cache();
        let key = StorageKey::create(PolicyContract::ID, 21);
        // Never commit these overrides. A separate snapshot sees the wrong interval.
        // A negative or oversized interval must leave the last good balance intact.
        for (bytes, ms) in [
            (3100_u32.to_le_bytes().to_vec(), 3100),
            (vec![0xff], 3100),
            (vec![0, 0, 0, 0, 1], 3100),
            (vec![0xff, 0xff, 0xff, 0xff, 0], u32::MAX),
            (7100_u32.to_le_bytes().to_vec(), 7100),
        ] {
            let item = StorageItem::from_bytes(bytes);
            if state.get(&key).is_some() {
                state.try_update(key.clone(), item).unwrap();
            } else {
                state.try_add(key.clone(), item).unwrap();
            }
            tracker.reset_batch();
            tracker.on_persist(&block, state.data_cache(), std::slice::from_ref(&app));
            tracker.commit().unwrap();
            let actual = if standard == "NEP-11" {
                find_prefix::<Nep11BalanceKey, TokenBalance>(db.as_ref(), &[0xf8], 2)
                    .unwrap()
                    .remove(0)
                    .1
            } else {
                find_prefix::<Nep17BalanceKey, TokenBalance>(db.as_ref(), &[0xe8], 2)
                    .unwrap()
                    .remove(0)
                    .1
            };
            assert_eq!(
                actual.balance,
                BigInt::from(previous.timestamp() + u64::from(ms)),
                "{standard}"
            );
            assert_eq!(actual.last_updated_block, 1);
        }
    }
}

#[test]
fn get_transfer_record_enforces_nep11_token_id_64_byte_bound() {
    let asset = UInt160::from([0x12; 20]);
    let from = UInt160::from([0x34; 20]);
    let to = UInt160::from([0x56; 20]);
    let valid_items = vec![
        StackItem::from_byte_string(from.to_bytes()),
        StackItem::from_byte_string(to.to_bytes()),
        StackItem::from_int(1),
        StackItem::from_byte_string(vec![0xAB; 64]),
    ];
    let valid = TrackerBase::get_transfer_record(&asset, &valid_items)
        .expect("64-byte NEP-11 tokenId must be accepted");
    assert_eq!(valid.token_id, Some(vec![0xAB; 64]));

    let oversized_items = vec![
        StackItem::from_byte_string(from.to_bytes()),
        StackItem::from_byte_string(to.to_bytes()),
        StackItem::from_int(1),
        StackItem::from_byte_string(vec![0xAB; 65]),
    ];
    assert!(
        TrackerBase::get_transfer_record(&asset, &oversized_items).is_none(),
        "65-byte NEP-11 tokenId must be rejected"
    );

    let non_bytes_items = vec![
        StackItem::from_byte_string(from.to_bytes()),
        StackItem::from_byte_string(to.to_bytes()),
        StackItem::from_int(1),
        StackItem::from_int(7),
    ];
    assert!(
        TrackerBase::get_transfer_record(&asset, &non_bytes_items).is_none(),
        "non-ByteString NEP-11 tokenId must be rejected"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn retention_blocks_prunes_aged_transfer_history_while_preserving_balances() {
    use super::super::nep_17::nep17_balance_key::Nep17BalanceKey;
    use super::super::nep_17::nep17_transfer_key::Nep17TransferKey;
    use neo_storage::persistence::providers::MemoryStore;

    const BAL_PREFIX: u8 = 0xe8;
    const SENT_PREFIX: u8 = 0xe9;
    const RECV_PREFIX: u8 = 0xea;

    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).expect("neo system");
    let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut base = TrackerBase::new(Arc::clone(&db), 100, true, system.clone())
        .with_retention_blocks(Some(2), SENT_PREFIX);

    let asset = UInt160::from([0x11; 20]);
    let alice = UInt160::from([0x22; 20]);
    let bob = UInt160::from([0x33; 20]);

    for height in 1..=5u32 {
        let mut block = Block::new();
        block.header.set_index(height);
        block
            .header
            .set_timestamp(1_700_000_000_000 + u64::from(height) * 15_000);
        base.reset_batch();
        base.begin_block(&block);
        let bal_key = Nep17BalanceKey::new(bob, asset);
        let bal_val = base.token_balance(BigInt::from(height * 10));
        base.put(BAL_PREFIX, &bal_key, &bal_val)
            .expect("put balance");

        let record = TransferRecord {
            asset,
            from: alice,
            to: bob,
            token_id: None,
            amount: BigInt::from(10),
        };
        let mut idx = 0u32;
        base.record_block_or_transaction_transfer(
            None,
            SENT_PREFIX,
            RECV_PREFIX,
            &record,
            &mut idx,
            |user, ts, i| Nep17TransferKey::new(user, ts, asset, i),
        );
        base.finalize_block_retention();
        base.commit().expect("commit");
    }

    // With retention_blocks = 2 at tip = 5, cutoff = 3: blocks 1..=3 are pruned, 4..=5 remain.
    let count_prefix = |store: &Arc<dyn Store>, prefix: u8| -> usize {
        let snap = store.snapshot();
        let key_prefix = vec![prefix];
        ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::find(
            snap.as_ref(),
            Some(&key_prefix),
            SeekDirection::Forward,
        )
        .count()
    };
    let sent_count = count_prefix(&db, SENT_PREFIX);
    let recv_count = count_prefix(&db, RECV_PREFIX);
    let idx_count = count_prefix(&db, TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX);
    let bal_count = count_prefix(&db, BAL_PREFIX);

    assert_eq!(
        sent_count, 2,
        "only heights 4 and 5 sent history should remain"
    );
    assert_eq!(
        recv_count, 2,
        "only heights 4 and 5 received history should remain"
    );
    assert_eq!(
        idx_count, 2,
        "only heights 4 and 5 height-index entries should remain"
    );
    assert_eq!(bal_count, 1, "account balance record must never be pruned");

    // Without retention_blocks, no height-index keys are written.
    let db_unbounded: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut unbounded = TrackerBase::new(Arc::clone(&db_unbounded), 100, true, system.clone());
    let mut block = Block::new();
    block.header.set_index(1);
    block.header.set_timestamp(1_700_000_015_000);
    unbounded.reset_batch();
    unbounded.begin_block(&block);
    let record = TransferRecord {
        asset,
        from: alice,
        to: bob,
        token_id: None,
        amount: BigInt::from(10),
    };
    let mut idx = 0u32;
    unbounded.record_block_or_transaction_transfer(
        None,
        SENT_PREFIX,
        RECV_PREFIX,
        &record,
        &mut idx,
        |user, ts, i| Nep17TransferKey::new(user, ts, asset, i),
    );
    unbounded.finalize_block_retention();
    unbounded.commit().expect("commit unbounded");
    assert_eq!(
        count_prefix(&db_unbounded, TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX),
        0
    );

    system.shutdown().await.expect("shutdown");
}
