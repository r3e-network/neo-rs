use super::*;
use neo_execution::application_engine::NativeContract;
use neo_execution::ledger::{HeaderCache, LedgerContext};
use neo_execution::ledger_contract::LedgerContract;
use neo_execution::native::NativeHelpers;
use neo_execution::{ContractManagement, GasToken};
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Header, Signer, Transaction};
use neo_protocol::witness::Witness;
use neo_storage::error::{StorageError, StorageResult};
use neo_storage::persistence::providers::memory_store::MemoryStore;
use neo_storage::persistence::{
    ReadOnlyStore, ReadOnlyStoreGeneric, SeekDirection, StoreSnapshot, WriteStore,
    store::OnNewSnapshotDelegate, store_provider::StoreProvider,
};
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{OpCode, ScriptBuilder};
use num_bigint::BigInt;
use std::any::Any;

pub(super) fn transfer_block(
    system: &NeoSystem,
    from: UInt160,
    recipient: UInt160,
    amount: i64,
    witness: UInt160,
) -> neo_protocol::payloads::Block {
    let mut builder = ScriptBuilder::new();
    builder.emit_opcode(OpCode::PUSHNULL);
    builder.emit_push_int(amount);
    builder.emit_push(&recipient.to_bytes());
    builder.emit_push(&from.to_bytes());
    builder.emit_push_int(4);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(CallFlags::ALL.bits() as i64);
    builder.emit_push(b"transfer");
    builder.emit_push(&GasToken::new().hash().to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .expect("syscall");
    builder.emit_opcode(OpCode::ASSERT);

    let mut transaction = Transaction::new();
    transaction.set_nonce(1);
    transaction.set_system_fee(TEST_MODE_GAS);
    transaction.set_network_fee(0);
    transaction.set_valid_until_block(100);
    transaction.set_signers(vec![Signer::new(witness, WitnessScope::CALLED_BY_ENTRY)]);
    transaction.set_witnesses(vec![Witness::new()]);
    transaction.set_script(builder.to_array());

    let mut header = Header::new();
    header.set_index(1);
    header.set_prev_hash(system.genesis_block().hash());
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(1);
    header.witness = Witness::new();
    let mut block = neo_protocol::payloads::Block {
        header,
        transactions: vec![transaction],
    };
    block.rebuild_merkle_root();
    block
}

/// A memory store whose snapshots can fail the physical commit on demand.
///
/// Clones share the underlying map and the failure switch, so every transaction
/// opened through this store observes the same commit behaviour.
#[derive(Clone)]
struct FlakyStore {
    inner: MemoryStore,
    fail_commits: Arc<AtomicBool>,
}

struct FlakyStoreProvider {
    store: FlakyStore,
}

impl StoreProvider for FlakyStoreProvider {
    fn name(&self) -> &str {
        "Flaky"
    }

    fn get_store(&self, _path: &str) -> StorageResult<Arc<dyn Store>> {
        Ok(Arc::new(self.store.clone()))
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for FlakyStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        self.inner.try_get(key)
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.inner.find(key_prefix, direction)
    }
}

impl ReadOnlyStore for FlakyStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for FlakyStore {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.inner.delete(key)
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.inner.put(key, value)
    }
}

impl Store for FlakyStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        Arc::new(FlakySnapshot {
            inner: self.inner.snapshot(),
            store: self.clone(),
        })
    }

    fn on_new_snapshot(&self, _handler: OnNewSnapshotDelegate) {}

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct FlakySnapshot {
    inner: Arc<dyn StoreSnapshot>,
    store: FlakyStore,
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for FlakySnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.inner.try_get(key)
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        self.inner.find(key_prefix, direction)
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for FlakySnapshot {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        Arc::get_mut(&mut self.inner)
            .ok_or_else(shared_snapshot_error)?
            .delete(key)
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        Arc::get_mut(&mut self.inner)
            .ok_or_else(shared_snapshot_error)?
            .put(key, value)
    }
}

/// Each test snapshot is created and consumed by a single writer; a shared
/// handle means the fixture was misused, so fail loudly instead.
fn shared_snapshot_error() -> StorageError {
    StorageError::InvalidOperation {
        message: "flaky test snapshot is shared".to_string(),
    }
}

impl StoreSnapshot for FlakySnapshot {
    fn store(&self) -> Arc<dyn Store> {
        Arc::new(self.store.clone())
    }

    fn try_commit(&mut self) -> Result<(), StorageError> {
        if self.store.fail_commits.load(Ordering::SeqCst) {
            return Err(StorageError::InvalidOperation {
                message: "injected physical commit failure".to_string(),
            });
        }
        Arc::get_mut(&mut self.inner)
            .ok_or_else(shared_snapshot_error)?
            .try_commit()
    }
}

fn execution_observation(executions: &[ApplicationExecuted]) -> Vec<String> {
    executions
        .iter()
        .map(|execution| {
            format!(
                "{:?}|{:?}|{}|{:?}|{:?}|{:?}|{:?}",
                execution.trigger,
                execution.vm_state,
                execution.gas_consumed,
                execution.exception,
                execution.stack,
                execution.notifications,
                execution.logs
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn block_level_transfer_modes_match_and_faults_roll_back() {
    let settings = ProtocolSettings::testnet();
    let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x42; 20]).expect("recipient");
    let stranger = UInt160::from_bytes(&[0x24; 20]).expect("stranger");
    let mut expected_success = None;
    let mut expected_faults = None;

    for mode in [
        ExecutionMode::Canonical,
        ExecutionMode::Auto,
        ExecutionMode::Verify,
    ] {
        let system = NeoSystem::new(settings.clone(), None, None).expect("system");
        let block = transfer_block(&system, sender, recipient, 1_000, sender);
        let before = GasToken::new()
            .balance_of_snapshot(&system.store_cache(), &sender)
            .expect("sender balance");
        let executions = system
            .persist_block_with_receipts_and_execution_mode((block).clone(), mode)
            .expect("successful transfer");
        let success = execution_observation(&executions);
        assert_eq!(executions[1].vm_state, VmState::HALT);
        assert_eq!(
            GasToken::new()
                .balance_of_snapshot(&system.store_cache(), &recipient)
                .expect("recipient balance"),
            BigInt::from(1_000)
        );
        assert_eq!(
            before
                - GasToken::new()
                    .balance_of_snapshot(&system.store_cache(), &sender)
                    .expect("sender balance after"),
            BigInt::from(TEST_MODE_GAS + 1_000)
        );
        if let Some(expected) = &expected_success {
            assert_eq!(expected, &success, "success differs in {}", mode.as_str());
        } else {
            expected_success = Some(success);
        }
        // The direct-dispatch counter now crosses the strategy port, so a
        // miswired observer would silently stop reporting here.
        match mode {
            ExecutionMode::Canonical => assert_eq!(
                system.execution_stats().direct_transfer_count(),
                0,
                "canonical mode must not report a direct dispatch"
            ),
            ExecutionMode::Auto | ExecutionMode::Verify => assert!(
                system.execution_stats().direct_transfer_count() > 0,
                "{} must report a direct dispatch",
                mode.as_str()
            ),
        }

        let sender_after_success = GasToken::new()
            .balance_of_snapshot(&system.store_cache(), &sender)
            .expect("sender after success");
        let mut fault_observations = Vec::new();
        let mut previous_hash = block.try_hash().expect("block hash");
        for (offset, (from, amount)) in [(sender, i64::MAX), (stranger, 1)].into_iter().enumerate()
        {
            // The fee payer remains funded; the second case faults because
            // the transfer source is not a transaction witness.
            let mut fault = transfer_block(&system, from, recipient, amount, sender);
            fault.header.set_index(2 + offset as u32);
            fault.header.set_prev_hash(previous_hash);
            fault.rebuild_merkle_root();
            previous_hash = fault.try_hash().expect("fault block hash");
            let executions = system
                .persist_block_with_receipts_and_execution_mode((fault).clone(), mode)
                .expect("faulting transactions are persisted with rollback");
            assert_eq!(executions[1].vm_state, VmState::FAULT);
            fault_observations.push(execution_observation(&executions));
        }
        // Fault rolls back token movements, not the canonical block fee burn.
        assert_eq!(
            sender_after_success
                - GasToken::new()
                    .balance_of_snapshot(&system.store_cache(), &sender)
                    .expect("sender after faults"),
            BigInt::from(2 * TEST_MODE_GAS)
        );
        assert_eq!(
            GasToken::new()
                .balance_of_snapshot(&system.store_cache(), &recipient)
                .expect("recipient after faults"),
            BigInt::from(1_000)
        );
        if let Some(expected) = &expected_faults {
            assert_eq!(
                expected,
                &fault_observations,
                "fault differs in {}",
                mode.as_str()
            );
        } else {
            expected_faults = Some(fault_observations);
        }
        system.shutdown().await.expect("shutdown");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn consecutive_empty_blocks_keep_native_pipeline_across_committee_refresh() {
    let settings = ProtocolSettings::testnet();
    let block_count = 2 * settings.committee_members_count() as u32 + 2;
    let system = NeoSystem::new(settings, None, None).expect("system");
    let mut previous_hash = system.genesis_block().hash();

    for index in 1..=block_count {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(previous_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index));
        header.witness = Witness::new();
        let payload = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        previous_hash = payload.try_hash().expect("empty block hash");
        let executions = system
            .persist_block_with_receipts_and_execution_mode((payload).clone(), ExecutionMode::Auto)
            .expect("empty block");
        assert_eq!(executions.len(), 2, "OnPersist/PostPersist must both run");
        assert!(
            executions
                .iter()
                .all(|execution| execution.vm_state == VmState::HALT)
        );
        assert_eq!(system.current_block_index(), index);
    }
    system.shutdown().await.expect("shutdown");
}

/// Builds an empty single-witness block on top of `prev_hash`.
fn empty_block_at(index: u32, prev_hash: neo_primitives::UInt256) -> neo_protocol::payloads::Block {
    let mut header = Header::new();
    header.set_index(index);
    header.set_prev_hash(prev_hash);
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(u64::from(index));
    header.witness = Witness::new();
    neo_protocol::payloads::Block {
        header,
        transactions: Vec::new(),
    }
}

/// State-service settings that persist a state root for every height.
fn state_service_settings(
    settings: &ProtocolSettings,
) -> crate::state_service::StateServiceSettings {
    crate::state_service::StateServiceSettings {
        full_state: false,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: crate::state_service::UnhandledExceptionPolicy::Ignore,
    }
}

/// Empty-block differential across execution engines: for one identical empty
/// block, every mode must produce the same receipts, ledger pointer and state
/// root. This pins the canonical empty-block outcome the hook fast paths must
/// keep reproducing.
#[tokio::test(flavor = "multi_thread")]
async fn empty_block_receipts_roots_and_pointers_match_across_execution_modes() {
    let settings = ProtocolSettings::testnet();
    let mut expected: Option<(
        Vec<String>,
        neo_primitives::UInt256,
        neo_primitives::UInt256,
    )> = None;

    for mode in [
        ExecutionMode::Canonical,
        ExecutionMode::Auto,
        ExecutionMode::Verify,
    ] {
        let system = NeoSystem::new_with_state_service(
            settings.clone(),
            None,
            None,
            Some(state_service_settings(&settings)),
        )
        .expect("system");
        let block = empty_block_at(1, system.genesis_block().hash());
        let block_hash = block.try_hash().expect("empty block hash");

        let executions = system
            .persist_block_with_receipts_and_execution_mode((block).clone(), mode)
            .expect("empty block");

        assert_eq!(
            executions.len(),
            2,
            "OnPersist/PostPersist must both run in {}",
            mode.as_str()
        );
        assert!(
            executions
                .iter()
                .all(|execution| execution.vm_state == VmState::HALT),
            "empty block faulted in {}",
            mode.as_str()
        );
        assert!(
            executions[0].notifications.is_empty(),
            "an empty OnPersist must not notify in {}",
            mode.as_str()
        );

        let ledger = LedgerContract::new();
        let store_cache = system.store_cache();
        assert_eq!(ledger.current_index(&store_cache).expect("ledger index"), 1);
        assert_eq!(
            ledger.current_hash(&store_cache).expect("ledger hash"),
            block_hash
        );

        let handlers = system.state_commit_handlers().expect("state handlers");
        let root = handlers
            .get_state_root(1)
            .expect("a state root record per height");
        assert_eq!(root.index, 1);
        assert_eq!(
            handlers.current_root_hash(),
            Some(root.root_hash),
            "process-local root must match the persisted root in {}",
            mode.as_str()
        );

        let observation = (
            execution_observation(&executions),
            block_hash,
            root.root_hash,
        );
        match &expected {
            Some(expected) => assert_eq!(
                expected,
                &observation,
                "empty block differs in {}",
                mode.as_str()
            ),
            None => expected = Some(observation),
        }

        system.shutdown().await.expect("shutdown");
    }
}

/// Consecutive-empty-block regression: the optimized hooks must not remove any
/// per-height transition. Every empty block still runs both persist triggers,
/// advances the ledger pointer, persists a state-root record, and NEO still
/// refreshes the committee at the committee-size boundary.
#[tokio::test(flavor = "multi_thread")]
async fn consecutive_empty_blocks_keep_height_dependent_transitions() {
    let settings = ProtocolSettings::testnet();
    let committee = u32::try_from(settings.committee_members_count()).expect("committee size");
    let block_count = 2 * committee + 1;
    let system = NeoSystem::new_with_state_service(
        settings.clone(),
        None,
        None,
        Some(state_service_settings(&settings)),
    )
    .expect("system");
    let handlers = system.state_commit_handlers().expect("state handlers");
    let neo = neo_execution::NeoToken::new();
    let mut previous_hash = system.genesis_block().hash();
    let mut refreshed_committee: Option<Vec<Vec<u8>>> = None;
    let mut refresh_heights = Vec::new();

    for index in 1..=block_count {
        let payload = empty_block_at(index, previous_hash);
        previous_hash = payload.try_hash().expect("empty block hash");
        let executions = system
            .persist_block_with_receipts_and_execution_mode((payload).clone(), ExecutionMode::Auto)
            .expect("empty block");

        assert_eq!(
            executions.len(),
            2,
            "OnPersist/PostPersist must both run at height {index}"
        );
        assert!(
            executions
                .iter()
                .all(|execution| execution.vm_state == VmState::HALT),
            "empty block faulted at height {index}"
        );
        // No fee burn, no notary or oracle reward, no token transfer: an
        // empty block's OnPersist emits no notification.
        assert!(
            executions[0].notifications.is_empty(),
            "empty OnPersist emitted a notification at height {index}"
        );

        // Ledger pointer transition for every height.
        assert_eq!(system.current_block_index(), index);
        let ledger = LedgerContract::new();
        let store_cache = system.store_cache();
        assert_eq!(
            ledger.current_index(&store_cache).expect("ledger index"),
            index,
            "ledger index must follow the tip at height {index}"
        );
        assert_eq!(
            ledger.current_hash(&store_cache).expect("ledger hash"),
            previous_hash,
            "ledger hash must follow the tip at height {index}"
        );

        // A state-root record is persisted for every height, even when the
        // root value is unchanged because the block had no transactions.
        let root = handlers
            .get_state_root(index)
            .unwrap_or_else(|| panic!("no state root record at height {index}"));
        assert_eq!(root.index, index);
        assert_eq!(handlers.current_root_hash(), Some(root.root_hash));

        // NEO committee state across the committee-size boundary. Genesis
        // initialises it and every refresh height rewrites it, so on an empty
        // chain it must stay present, non-empty and drift-free.
        let committee_now = neo.committee_from_snapshot(&store_cache).map_or_else(
            || panic!("committee missing at height {index}"),
            |keys| {
                keys.iter()
                    .map(|key| key.as_bytes().to_vec())
                    .collect::<Vec<_>>()
            },
        );
        assert!(
            !committee_now.is_empty(),
            "committee empty at height {index}"
        );
        match &refreshed_committee {
            Some(expected) => assert_eq!(
                expected, &committee_now,
                "committee drifted at height {index}"
            ),
            None => refreshed_committee = Some(committee_now),
        }
        if index % committee == 0 {
            refresh_heights.push(index);
        }
    }

    assert_eq!(
        refresh_heights,
        vec![committee, 2 * committee],
        "committee refresh heights must stay on the committee-size boundary"
    );
    assert_eq!(system.current_block_index(), block_count);
    system.shutdown().await.expect("shutdown");
}

#[test]
fn execution_recorder_is_empty_before_capture() {
    let recorder = ExecutionRecorder::default();
    assert!(recorder.snapshot_shared().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_block_batch_physical_commit_failure_poisons_system() {
    let settings = ProtocolSettings::default();
    let fail_commits = Arc::new(AtomicBool::new(false));
    let provider: Arc<dyn StoreProvider> = Arc::new(FlakyStoreProvider {
        store: FlakyStore {
            inner: MemoryStore::new(),
            fail_commits: Arc::clone(&fail_commits),
        },
    });
    // Genesis is persisted while the store is healthy, so only the batch's
    // single physical commit fails.
    let system = NeoSystem::new(settings, Some(provider), None).expect("system");
    assert!(!system.is_persistence_poisoned());

    let mut blocks = Vec::new();
    let mut previous_hash = system.genesis_block().hash();
    for index in 1..=2u32 {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(previous_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index));
        header.witness = Witness::new();
        let payload = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        previous_hash = payload.try_hash().expect("empty block hash");
        blocks.push(payload);
    }

    fail_commits.store(true, Ordering::SeqCst);
    let error =
        expect_err(system.persist_consecutive_empty_blocks_without_runtime_cache(blocks.clone()));
    assert!(
        error.contains("injected physical commit failure"),
        "unexpected error: {error}"
    );
    assert!(
        system.is_persistence_poisoned(),
        "a failed batch commit must poison the system"
    );

    let error = expect_err(system.persist_block((blocks[0]).clone()));
    assert!(
        error.to_lowercase().contains("poisoned"),
        "unexpected error: {error}"
    );
    let error = expect_err(system.persist_consecutive_empty_blocks_without_runtime_cache(blocks));
    assert!(
        error.to_lowercase().contains("poisoned"),
        "unexpected error: {error}"
    );
    system.shutdown().await.expect("shutdown");
}

/// Unwraps a persistence error without requiring `Debug` on the success value.
fn expect_err<T>(result: Result<T, String>) -> String {
    match result {
        Ok(_) => panic!("expected a persistence error"),
        Err(error) => error,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn persisted_store_rehydrates_ledger_tip_and_native_contract_cache() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let genesis_hash = system.genesis_block().hash();
    let store_cache = system.store_cache();

    let ledger_hash = LedgerContract::new().hash();
    assert!(
        ContractManagement::get_contract_from_snapshot(store_cache.data_cache(), &ledger_hash)
            .unwrap()
            .is_some()
    );

    let mut header = Header::new();
    header.set_index(1);
    header.set_prev_hash(genesis_hash);
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(1);
    header.witness = Witness::new();
    let payload = neo_protocol::payloads::Block {
        header,
        transactions: Vec::new(),
    };
    let block = (payload).clone();
    let block_hash = block.hash();
    system.persist_block(block).expect("persist block");

    let store_cache = system.store_cache();
    let ledger = Arc::new(LedgerContext::default());
    let header_cache = Arc::new(HeaderCache::new());
    neo_execution::ledger::hydrate_ledger(&store_cache, &ledger, &header_cache)
        .expect("rehydrate persisted chain");
    assert_eq!(ledger.current_height(), 1);
    assert_eq!(ledger.block_hash_at(0), Some(genesis_hash));
    assert_eq!(ledger.block_hash_at(1), Some(block_hash));
    assert_eq!(header_cache.count(), 2);
    system.shutdown().await.expect("shutdown");
}

#[test]
fn fast_path_counters_classify_each_outcome_once() {
    let stats = ExecutionStats::default();

    stats.record_strategy_outcome(ExecutionStrategy::DirectTransfer, VmState::HALT, None);
    stats.record_strategy_outcome(ExecutionStrategy::DirectTransfer, VmState::FAULT, None);
    stats.record_strategy_outcome(
        ExecutionStrategy::DirectTransfer,
        VmState::HALT,
        Some("direct fingerprint diverged"),
    );
    stats.record_strategy_outcome(
        ExecutionStrategy::Canonical,
        VmState::HALT,
        Some("missing isolated verification context"),
    );
    // A canonical run without a recorded reason is the configured canonical
    // mode, not a fallback.
    stats.record_strategy_outcome(ExecutionStrategy::Canonical, VmState::HALT, None);

    let snapshot = stats.fast_path_snapshot();
    assert_eq!(snapshot.direct_halts, 2);
    assert_eq!(snapshot.direct_faults, 1);
    assert_eq!(snapshot.canonical_fallbacks, 1);
    assert_eq!(snapshot.verification_mismatches, 1);
    // Outcome classification never invents direct attempts; the strategy
    // layer reports those before the result is known.
    assert_eq!(snapshot.direct_attempts, 0);
}

#[test]
fn fast_path_declines_are_counted_from_the_observer_port() {
    let stats = ExecutionStats::default();

    stats.record_fast_path_decline(DirectTransferDeclineReason::ParticipantKind);
    stats.record_fast_path_decline(DirectTransferDeclineReason::InstructionBudget);
    stats.record_direct_transfer_attempt();

    let snapshot = stats.fast_path_snapshot();
    assert_eq!(snapshot.eligibility_declines, 2);
    assert_eq!(snapshot.decline_participant_kind, 1);
    assert_eq!(snapshot.decline_instruction_budget, 1);
    assert_eq!(snapshot.decline_engine_state, 0);
    assert_eq!(snapshot.direct_attempts, 1);
    assert_eq!(stats.direct_transfer_count(), 1);
}

#[test]
fn profiling_disabled_keeps_mpt_timings_at_zero() {
    let stats = ExecutionStats::default();
    stats.record_state_root_profile(
        Duration::from_millis(10),
        Duration::from_millis(20),
        MptProfileSnapshot {
            update: Duration::from_millis(5),
            hash: Duration::from_millis(2),
            ..MptProfileSnapshot::default()
        },
    );

    let profile = stats.profile_snapshot();
    assert!(!profile.enabled);
    assert_eq!(profile.mpt, Duration::ZERO);
    assert_eq!(profile.mpt_update, Duration::ZERO);

    stats.set_profiling(true);
    stats.record_state_root_profile(
        Duration::from_millis(10),
        Duration::from_millis(20),
        MptProfileSnapshot {
            update: Duration::from_millis(5),
            hash: Duration::from_millis(2),
            ..MptProfileSnapshot::default()
        },
    );

    let profile = stats.profile_snapshot();
    assert!(profile.enabled);
    assert_eq!(profile.mpt, Duration::from_millis(20));
    assert_eq!(profile.mpt_update, Duration::from_millis(5));
    assert_eq!(profile.mpt_hash, Duration::from_millis(2));
}

#[test]
fn state_root_profile_sink_follows_the_profiling_switch() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let cache = Arc::new(neo_storage::persistence::StoreCache::new(store));
    let handlers = crate::state_service::StateServiceCommitHandlers::new(cache, false)
        .expect("state handlers");
    let stats = Arc::new(ExecutionStats::default());

    assert!(!handlers.profile_sink_registered());

    install_state_root_profile_sink(&handlers, &stats, true);
    assert!(handlers.profile_sink_registered());

    install_state_root_profile_sink(&handlers, &stats, false);
    assert!(!handlers.profile_sink_registered());
}

#[tokio::test(flavor = "multi_thread")]
async fn execution_profiling_switch_is_observation_only() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    // This instance runs without a state service, so the switch only flips
    // the profiling gate and must never touch an execution result.
    assert!(system.state_commit_handlers().is_none());
    assert!(!system.execution_stats().profile_snapshot().enabled);

    system.set_execution_profiling(true);
    assert!(system.execution_stats().profile_snapshot().enabled);
    assert!(system.state_commit_handlers().is_none());

    system.set_execution_profiling(false);
    assert!(!system.execution_stats().profile_snapshot().enabled);

    system.shutdown().await.expect("shutdown");
}

#[test]
fn persistence_stage_nesting_names_every_overlapping_stage() {
    // Consumers such as the offline `.acc` import summary publish each stage
    // as its own measurement, so the rule that overlapping stages are never
    // summed has to stay discoverable at the definition site.
    for relation in [
        "transaction_vm<transaction_loop",
        "state_change_extraction+mpt<participant_precommit",
        "store_database_write<store_commit",
    ] {
        assert!(
            PERSISTENCE_STAGE_NESTING.contains(relation),
            "PERSISTENCE_STAGE_NESTING lost the {relation} relation"
        );
    }
}

/// End-to-end ExEx-style post-persist broadcast: a block with storage changes
/// publishes (block, state root, changeset) exactly once to event-bus
/// subscribers once the block commits.
#[tokio::test(flavor = "multi_thread")]
async fn post_persist_commit_broadcast_reaches_event_stream_subscribers() {
    let settings = ProtocolSettings::testnet();
    let system = NeoSystem::new_with_state_service(
        settings.clone(),
        None,
        None,
        Some(state_service_settings(&settings)),
    )
    .expect("system");

    let mut rx = system.event_bus().subscribe_post_persist_commit();

    let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x42; 20]).expect("recipient");
    let block = transfer_block(&system, sender, recipient, 1_000, sender);
    let block_hash = block.try_hash().expect("block hash");
    system
        .persist_block_with_receipts_and_execution_mode((block).clone(), ExecutionMode::Canonical)
        .expect("successful transfer");

    let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("post-persist timeout")
        .expect("post-persist event");
    assert_eq!(event.index, 1);
    assert_eq!(event.block_hash, block_hash);
    assert_eq!(event.block.hash(), block_hash);
    assert_eq!(event.block.index(), 1);
    assert!(
        !event.changeset.is_empty(),
        "a transfer must change storage"
    );
    let handlers = system.state_commit_handlers().expect("state handlers");
    let root = handlers.get_state_root(1).expect("persisted root");
    assert_eq!(event.state_root, root.root_hash);

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), rx.recv())
            .await
            .is_err(),
        "exactly one broadcast per committed block"
    );

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn execution_recorder_shares_snapshot_until_next_publish_and_respects_subscribers() {
    fn make_executed(gas: i64) -> ApplicationExecuted {
        ApplicationExecuted::new(
            None,
            TriggerType::Application,
            VmState::HALT,
            None,
            gas,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
    }

    let event_bus = super::super::event_bus::SystemEventBus::new();
    let recorder = ExecutionRecorder::with_event_bus(event_bus.clone());

    // Unsubscribed publish still records execution cleanly.
    recorder.publish(make_executed(10));
    let snap1 = recorder.snapshot_shared();
    let snap2 = recorder.snapshot_shared();
    assert!(Arc::ptr_eq(&snap1, &snap2));
    assert_eq!(snap1.len(), 1);
    assert_eq!(snap1[0].gas_consumed, 10);

    // Subscribe a receiver and verify subsequent publish invalidates cached snapshot and delivers event.
    let mut rx = event_bus.subscribe_application_executed();

    recorder.publish(make_executed(25));
    let snap3 = recorder.snapshot_shared();
    assert!(!Arc::ptr_eq(&snap1, &snap3));
    assert_eq!(snap3.len(), 2);
    assert_eq!(snap3[1].gas_consumed, 25);

    let received = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .expect("executed timeout")
        .expect("executed event");
    assert_eq!(received.gas_consumed, 25);

    let taken = recorder.take_executions();
    assert_eq!(taken.len(), 2);
    assert!(recorder.snapshot_shared().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn single_empty_fast_path_matches_canonical_across_committee_refresh() {
    let settings = ProtocolSettings::default();
    let fast_system = NeoSystem::new(settings.clone(), None, None).expect("fast system");
    let canonical_system = NeoSystem::new(settings, None, None).expect("canonical system");

    let mut prev_hash = fast_system.genesis_block().hash();
    assert_eq!(prev_hash, canonical_system.genesis_block().hash());

    // Persist 25 consecutive empty blocks (crossing committee refresh at height 21).
    for height in 1..=25u32 {
        let mut header = Header::new();
        header.set_index(height);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(height) * 15_000);
        header.witness = Witness::new();
        let mut payload = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        payload.rebuild_merkle_root();
        let exec_block = (payload).clone();
        prev_hash = exec_block.hash();

        fast_system
            .persist_block(exec_block.clone())
            .expect("fast empty persist");
        canonical_system
            .persist_block_with_execution_mode(exec_block, ExecutionMode::Verify)
            .expect("canonical empty persist");
    }

    let fast_entries: Vec<(Vec<u8>, Vec<u8>)> = fast_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
        .collect();
    let canonical_entries: Vec<(Vec<u8>, Vec<u8>)> = canonical_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
        .collect();
    assert_eq!(
        fast_entries, canonical_entries,
        "single empty-block fast path must match canonical Verify storage byte-for-byte"
    );

    fast_system.shutdown().await.expect("fast shutdown");
    canonical_system
        .shutdown()
        .await
        .expect("canonical shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn single_empty_fast_path_with_receipts_matches_canonical_across_committee_refresh() {
    let settings = ProtocolSettings::default();
    let fast_system = NeoSystem::new(settings.clone(), None, None).expect("fast system");
    let canonical_system = NeoSystem::new(settings, None, None).expect("canonical system");

    let mut prev_hash = fast_system.genesis_block().hash();
    assert_eq!(prev_hash, canonical_system.genesis_block().hash());

    for height in 1..=25u32 {
        let mut header = Header::new();
        header.set_index(height);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(height) * 15_000);
        header.witness = Witness::new();
        let mut payload = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        payload.rebuild_merkle_root();
        let exec_block = (payload).clone();
        prev_hash = exec_block.hash();

        let fast_receipts = fast_system
            .persist_block_with_receipts_and_execution_mode(exec_block.clone(), ExecutionMode::Auto)
            .expect("fast empty persist with receipts");
        let canonical_receipts = canonical_system
            .persist_block_with_receipts_and_execution_mode(exec_block, ExecutionMode::Verify)
            .expect("canonical empty persist with receipts");

        assert_eq!(
            fast_receipts.len(),
            canonical_receipts.len(),
            "receipt count mismatch at height {height}"
        );
        for (fast_r, canon_r) in fast_receipts.iter().zip(canonical_receipts.iter()) {
            assert_eq!(fast_r.transaction.is_some(), canon_r.transaction.is_some());
            assert_eq!(fast_r.trigger, canon_r.trigger);
            assert_eq!(fast_r.vm_state, canon_r.vm_state);
            assert_eq!(fast_r.exception, canon_r.exception);
            assert_eq!(fast_r.gas_consumed, canon_r.gas_consumed);
            assert_eq!(fast_r.stack, canon_r.stack);
            assert_eq!(fast_r.logs.len(), canon_r.logs.len());
            assert_eq!(fast_r.notifications.len(), canon_r.notifications.len());
            for (fn_, cn_) in fast_r
                .notifications
                .iter()
                .zip(canon_r.notifications.iter())
            {
                assert_eq!(fn_.script_hash, cn_.script_hash);
                assert_eq!(fn_.event_name, cn_.event_name);
                assert_eq!(fn_.state, cn_.state);
            }
        }
    }

    let fast_entries: Vec<(Vec<u8>, Vec<u8>)> = fast_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
        .collect();
    let canonical_entries: Vec<(Vec<u8>, Vec<u8>)> = canonical_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
        .collect();
    assert_eq!(
        fast_entries, canonical_entries,
        "single empty-block receipt fast path must match canonical Verify storage byte-for-byte"
    );

    fast_system.shutdown().await.expect("fast shutdown");
    canonical_system
        .shutdown()
        .await
        .expect("canonical shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_block_batch_pre_state_failure_does_not_poison_system() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings, None, None).expect("system");
    let genesis_hash = system.genesis_block().hash();

    let make_empty = |index: u32, prev_hash: UInt256| -> Block {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index) * 1_000);
        header.witness = Witness::new();
        let mut payload = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        payload.rebuild_merkle_root();
        (payload).clone()
    };

    let b1 = make_empty(1, genesis_hash);
    let b3 = make_empty(3, b1.hash());
    let err = expect_err(system.persist_block_batch(vec![b1.clone(), b3]));
    assert!(err.contains("contiguous"));
    assert!(
        !system.is_persistence_poisoned(),
        "pre-state validation error must not poison NeoSystem"
    );
    system
        .persist_block(b1)
        .expect("system must still persist valid blocks");
    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_and_execution_stats_stay_bounded_against_extreme_inputs() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings, None, None).expect("system");
    let context = system.context();

    assert!(context.headers_from_index(u32::MAX, 16).is_empty());
    assert!(
        context
            .block_hashes_from(&system.genesis_block().hash(), usize::MAX)
            .is_empty()
    );

    let stats = ExecutionStats::default();
    stats.profiling_enabled.store(true, Ordering::Relaxed);
    let profiler: &dyn neo_execution::application_engine::ApplicationEngineProfiler = &stats;
    for i in 0..10_050u32 {
        let method = format!("m_{i}");
        profiler.record_contract_call(
            UInt160::zero(),
            &method,
            1,
            std::time::Duration::from_nanos(1),
        );
    }
    assert_eq!(stats.contract_call_profile.lock().len(), 10_001);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn simple_tx_fast_path_receipts_omit_script_container_on_persist_hooks() {
    let settings = ProtocolSettings::testnet();
    let fast_system = NeoSystem::new(settings.clone(), None, None).expect("fast system");
    let canonical_system = NeoSystem::new(settings.clone(), None, None).expect("canonical system");

    let bft_account = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x42u8; 20]).expect("recipient");
    let payload = transfer_block(&fast_system, bft_account, recipient, 1_000_000, bft_account);
    let exec_block = (payload).clone();

    let fast_receipts = fast_system
        .persist_block_with_receipts_and_execution_mode(exec_block.clone(), ExecutionMode::Auto)
        .expect("fast persist");
    let canonical_receipts = canonical_system
        .persist_block_with_receipts_and_execution_mode(exec_block, ExecutionMode::Verify)
        .expect("canonical persist");

    assert_eq!(fast_receipts.len(), canonical_receipts.len());
    for (fast_r, canon_r) in fast_receipts.iter().zip(canonical_receipts.iter()) {
        assert_eq!(fast_r.trigger, canon_r.trigger);
        assert_eq!(
            fast_r.gas_consumed, canon_r.gas_consumed,
            "gas_consumed mismatch for trigger {:?}",
            fast_r.trigger
        );
        assert_eq!(
            fast_r.exception, canon_r.exception,
            "exception mismatch for trigger {:?}",
            fast_r.trigger
        );
        assert_eq!(
            fast_r.stack, canon_r.stack,
            "stack mismatch for trigger {:?}",
            fast_r.trigger
        );
        assert_eq!(
            fast_r.logs.len(),
            canon_r.logs.len(),
            "log count mismatch for trigger {:?}",
            fast_r.trigger
        );
        for (fl, cl) in fast_r.logs.iter().zip(canon_r.logs.iter()) {
            assert_eq!(
                fl.script_container.is_some(),
                cl.script_container.is_some(),
                "log script_container presence mismatch for trigger {:?}",
                fast_r.trigger
            );
            assert_eq!(fl.script_hash, cl.script_hash);
            assert_eq!(fl.message, cl.message);
        }
        assert_eq!(fast_r.notifications.len(), canon_r.notifications.len());
        for (fn_, cn_) in fast_r
            .notifications
            .iter()
            .zip(canon_r.notifications.iter())
        {
            assert_eq!(
                fn_.script_container.is_some(),
                cn_.script_container.is_some(),
                "script_container presence mismatch for trigger {:?}",
                fast_r.trigger
            );
            assert_eq!(fn_.script_hash, cn_.script_hash);
            assert_eq!(fn_.event_name, cn_.event_name);
            assert_eq!(fn_.state, cn_.state);
        }
    }

    fast_system.shutdown().await.expect("fast shutdown");
    canonical_system
        .shutdown()
        .await
        .expect("canonical shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn state_root_batch_session_matches_single_block_roots_and_proofs_across_batches_and_handoff()
{
    let settings = ProtocolSettings::testnet();
    let ss_cfg = Some(crate::state_service::StateServiceSettings {
        full_state: true,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: crate::state_service::UnhandledExceptionPolicy::StopPlugin,
    });
    let batch_system =
        NeoSystem::new_with_state_service(settings.clone(), None, None, ss_cfg.clone())
            .expect("batch system");
    let single_system = NeoSystem::new_with_state_service(settings.clone(), None, None, ss_cfg)
        .expect("single system");

    let make_empty = |index: u32, prev_hash: UInt256| -> Block {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(1_700_000_000_000 + u64::from(index) * 15_000);
        header.witness = Witness::new();
        let mut payload = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        payload.rebuild_merkle_root();
        (payload).clone()
    };

    let bft_account = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x55u8; 20]).expect("recipient");

    let mut all_blocks = Vec::with_capacity(50);
    let mut prev_hash = batch_system.genesis_block().hash();
    for h in 1..=50u32 {
        let block = if h == 48 {
            let mut payload = transfer_block(
                &batch_system,
                bft_account,
                recipient,
                1_000_000,
                bft_account,
            );
            payload.header.set_index(h);
            payload.header.set_prev_hash(prev_hash);
            payload
                .header
                .set_timestamp(1_700_000_000_000 + u64::from(h) * 15_000);
            payload.rebuild_merkle_root();
            (payload).clone()
        } else {
            make_empty(h, prev_hash)
        };
        prev_hash = block.hash();
        all_blocks.push(block);
    }

    // Persist on reference system one block at a time.
    for block in all_blocks.clone() {
        single_system.persist_block(block).expect("single persist");
    }

    // Persist on batch system across 3 batches:
    // 1) 1..=25 (crosses committee refresh at 21 via StateRootBatchSession)
    // 2) 26..=45 (reuses SingleEmptyFastCache + opens fresh StateRootBatchSession)
    // 3) 46..=50 (empty blocks -> mid-batch handoff to tx block 48 -> empty blocks 49..=50)
    assert_eq!(
        batch_system
            .persist_block_batch(all_blocks[0..25].to_vec())
            .expect("batch 1"),
        25
    );
    assert_eq!(
        batch_system
            .persist_block_batch(all_blocks[25..45].to_vec())
            .expect("batch 2"),
        20
    );
    assert_eq!(
        batch_system
            .persist_block_batch(all_blocks[45..50].to_vec())
            .expect("batch 3"),
        5
    );

    let batch_handlers = batch_system
        .state_commit_handlers()
        .expect("batch handlers");
    let single_handlers = single_system
        .state_commit_handlers()
        .expect("single handlers");
    let batch_state_store = batch_system
        .context()
        .state_store_typed()
        .expect("state store")
        .expect("some state store");
    assert_eq!(batch_state_store.local_root_index_opt(), Some(50));

    let gas_hash = GasToken::new().hash();
    let supply_key = GasToken::raw_total_supply_key();
    let batch_store_cache = batch_system.store_cache();
    let single_store_cache = single_system.store_cache();
    for h in 0..=50u32 {
        let batch_root = batch_handlers.get_state_root(h).expect("batch root");
        let single_root = single_handlers.get_state_root(h).expect("single root");
        assert_eq!(
            batch_root.root_hash, single_root.root_hash,
            "StateRoot hash mismatch at height {h}"
        );
        if matches!(h, 1 | 10 | 21 | 25 | 30 | 45 | 48 | 50) {
            let batch_proof = crate::state_service::proofs::get_proof(
                &batch_store_cache,
                batch_root.root_hash,
                &gas_hash,
                &supply_key[4..],
            )
            .expect("batch proof");
            let single_proof = crate::state_service::proofs::get_proof(
                &single_store_cache,
                single_root.root_hash,
                &gas_hash,
                &supply_key[4..],
            )
            .expect("single proof");
            let batch_val =
                crate::state_service::proofs::verify_proof(batch_root.root_hash, &batch_proof)
                    .expect("batch verify proof");
            let single_val =
                crate::state_service::proofs::verify_proof(single_root.root_hash, &single_proof)
                    .expect("single verify proof");
            assert_eq!(
                batch_val, single_val,
                "MPT proven value mismatch at height {h}"
            );
            let mut batch_decoded =
                neo_mpt::StateProof::decode(&batch_proof).expect("decode batch proof");
            let mut single_decoded =
                neo_mpt::StateProof::decode(&single_proof).expect("decode single proof");
            batch_decoded.nodes.sort();
            single_decoded.nodes.sort();
            assert_eq!(
                batch_decoded, single_decoded,
                "MPT inclusion proof node set mismatch at height {h}"
            );
        }
    }

    let batch_entries: Vec<(Vec<u8>, Vec<u8>)> = batch_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
        .collect();
    let single_entries: Vec<(Vec<u8>, Vec<u8>)> = single_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
        .collect();
    assert_eq!(
        batch_entries, single_entries,
        "full store contents must match byte-for-byte after StateRootBatchSession"
    );

    batch_system.shutdown().await.expect("batch shutdown");
    single_system.shutdown().await.expect("single shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_caches_invalidate_when_store_mutated_externally() {
    use neo_execution::{GasToken, NativeHelpers, NeoToken};
    use neo_protocol::payloads::{Header, Witness};
    use neo_storage::persistence::StoreCache;
    use neo_storage::{StorageItem, StorageKey};
    use num_bigint::BigInt;

    let settings = ProtocolSettings::testnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("system");

    let external_set_gas_balance = |account: &UInt160, balance: i128| {
        let raw_key = GasToken::raw_account_key(account);
        let (buf, len) = GasToken::encode_account_state_i128_fast(balance);
        let mut sc = StoreCache::new_from_snapshot(system.store().snapshot());
        sc.update(
            StorageKey::from_bytes(&raw_key),
            StorageItem::from_bytes(buf[..len].to_vec()),
        );
        sc.try_commit().expect("external store commit");
    };

    let make_empty = |index: u32, prev_hash: UInt256| -> Block {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(1_700_000_000_000 + u64::from(index) * 15_000);
        header.witness = Witness::new();
        let mut payload = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        payload.rebuild_merkle_root();
        (payload).clone()
    };

    // 1) Populate `empty_fast_cache` with block 1.
    let block1 = make_empty(1, system.genesis_block().hash());
    let hash1 = block1.hash();
    system.persist_block(block1).expect("persist block 1");

    // Mutate committee member #2's GAS balance directly in the backing store
    // (simulating an out-of-band store write that bumps `state_generation()`).
    let committee = NeoToken::new()
        .committee_script_hashes_snapshot(system.store_cache().data_cache(), &settings)
        .expect("committee");
    let target_member = committee[2 % committee.len()];
    let gas = GasToken::new();
    let before_balance = gas
        .balance_of_i128_snapshot(system.store_cache().data_cache(), &target_member)
        .expect("before balance");
    let injected_delta: i128 = 123_456_789;
    let mutated_balance = before_balance + injected_delta;
    external_set_gas_balance(&target_member, mutated_balance);

    // Persist block 2 (rewards `committee[2 % len]`): cache must detect generation change
    // and preserve `injected_delta` rather than overwriting with stale cached balance.
    let block2 = make_empty(2, hash1);
    let hash2 = block2.hash();
    system.persist_block(block2).expect("persist block 2");

    let reward = NeoToken::committee_reward_i128(
        &NeoToken::new().get_gas_per_block_snapshot(system.store_cache().data_cache(), 3),
    )
    .expect("committee reward");
    let after_block2 = gas
        .balance_of_i128_snapshot(system.store_cache().data_cache(), &target_member)
        .expect("after block 2");
    assert_eq!(
        after_block2,
        mutated_balance + reward,
        "SingleEmptyFastCache must invalidate on external store mutation"
    );

    // 2) External store mutation before `persist_block_batch` must ALSO invalidate
    //    `SingleEmptyFastCache` rather than letting `matches_for_batch` reuse stale balances.
    let member3 = committee[3 % committee.len()];
    let before_member3 = gas
        .balance_of_i128_snapshot(system.store_cache().data_cache(), &member3)
        .expect("before member 3");
    let mutated_member3 = before_member3 + injected_delta;
    external_set_gas_balance(&member3, mutated_member3);

    let block3 = make_empty(3, hash2);
    let hash3 = block3.hash();
    let block4 = make_empty(4, hash3);
    let hash4 = block4.hash();
    assert_eq!(
        system
            .persist_block_batch(vec![block3, block4])
            .expect("persist empty batch"),
        2
    );
    let after_batch_member3 = gas
        .balance_of_i128_snapshot(system.store_cache().data_cache(), &member3)
        .expect("after batch member 3");
    assert_eq!(
        after_batch_member3,
        mutated_member3 + reward,
        "SingleEmptyFastCache must invalidate before persist_block_batch on external store mutation"
    );

    // 3) External store mutation between two simple-tx blocks must invalidate `SingleSimpleTxFastCache`.
    let bft_account = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x66u8; 20]).expect("recipient");
    let mut tx_payload5 = transfer_block(&system, bft_account, recipient, 1_000_000, bft_account);
    tx_payload5.header.set_index(5);
    tx_payload5.header.set_prev_hash(hash4);
    tx_payload5
        .header
        .set_timestamp(1_700_000_000_000 + 5 * 15_000);
    tx_payload5.rebuild_merkle_root();
    let block5 = (tx_payload5).clone();
    let hash5 = block5.hash();
    system.persist_block(block5).expect("persist tx block 5");

    let recipient_after_5 = gas
        .balance_of_snapshot(system.store_cache().data_cache(), &recipient)
        .expect("recipient after 5");
    assert_eq!(recipient_after_5, BigInt::from(1_000_000u64));

    let extra_recipient: i128 = 777_000;
    external_set_gas_balance(&recipient, 1_000_000 + extra_recipient);

    let mut tx_payload6 = transfer_block(&system, bft_account, recipient, 500_000, bft_account);
    tx_payload6.header.set_index(6);
    tx_payload6.header.set_prev_hash(hash5);
    tx_payload6
        .header
        .set_timestamp(1_700_000_000_000 + 6 * 15_000);
    tx_payload6.rebuild_merkle_root();
    let block6 = (tx_payload6).clone();
    system.persist_block(block6).expect("persist tx block 6");

    let recipient_after_6 = gas
        .balance_of_snapshot(system.store_cache().data_cache(), &recipient)
        .expect("recipient after 6");
    assert_eq!(
        recipient_after_6,
        BigInt::from(1_000_000 + extra_recipient + 500_000),
        "SingleSimpleTxFastCache must invalidate on external store mutation"
    );

    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn hybrid_block_fast_op_matches_canonical_in_mixed_blocks_serial_and_parallel() {
    let settings = ProtocolSettings::testnet();
    let bft_account = NativeHelpers::get_bft_address(&settings.standby_validators());
    let alice = UInt160::from_bytes(&[0x11u8; 20]).expect("alice");
    let bob = UInt160::from_bytes(&[0x22u8; 20]).expect("bob");
    let carol = UInt160::from_bytes(&[0x33u8; 20]).expect("carol");
    let gas_hash = GasToken::new().hash();

    let make_gas_tx = |nonce: u32, from: UInt160, to: UInt160, amount: i64| {
        let mut builder = ScriptBuilder::new();
        builder.emit_opcode(OpCode::PUSHNULL);
        builder.emit_push_int(amount);
        builder.emit_push(&to.to_bytes());
        builder.emit_push(&from.to_bytes());
        builder.emit_push_int(4);
        builder.emit_opcode(OpCode::PACK);
        builder.emit_push_int(CallFlags::ALL.bits() as i64);
        builder.emit_push(b"transfer");
        builder.emit_push(&gas_hash.to_bytes());
        builder
            .emit_syscall("System.Contract.Call")
            .expect("syscall");
        builder.emit_opcode(OpCode::ASSERT);

        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_system_fee(100_000_000);
        tx.set_network_fee(10_000);
        tx.set_valid_until_block(1_000);
        tx.set_signers(vec![Signer::new(from, WitnessScope::CALLED_BY_ENTRY)]);
        tx.set_witnesses(vec![Witness::new()]);
        tx.set_script(builder.to_array());
        tx
    };

    let make_script_tx = |nonce: u32, sender: UInt160, script: Vec<u8>| {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_system_fee(100_000_000);
        tx.set_network_fee(10_000);
        tx.set_valid_until_block(1_000);
        tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
        tx.set_witnesses(vec![Witness::new()]);
        tx.set_script(script);
        tx
    };

    // Mixed block intentionally combines:
    // - plain GAS transfers (fast-op eligible),
    // - trivial RET (fast-op eligible),
    // - arbitrary non-template VM script (forces block out of block-level SimpleTxFastState),
    // - dependent GAS transfer spending newly received funds (triggers parallel conflict + replay fast-op),
    // - zero-amount transfer and self-transfer,
    // - insufficient-balance GAS transfer (must fall back to canonical VM and FAULT identically).
    let run_case = |mode: ExecutionMode, parallel: bool| {
        let settings = settings.clone();
        async move {
            let system = NeoSystem::new(settings, None, None).expect("neo system");
            system.set_parallel_execution(parallel);

            // Seed alice and bob with GAS (bob only enough for OnPersist fees so tx 3
            // still strictly depends on tx 0's 1B GAS transfer).
            let mut seed_header = Header::new();
            seed_header.set_index(1);
            seed_header.set_prev_hash(system.genesis_block().hash());
            seed_header.set_next_consensus(UInt160::zero());
            seed_header.set_timestamp(1_700_000_000_000);
            seed_header.witness = Witness::new();
            let mut seed_payload = neo_protocol::payloads::Block {
                header: seed_header,
                transactions: vec![
                    make_gas_tx(1, bft_account, alice, 5_000_000_000),
                    make_gas_tx(2, bft_account, bob, 300_000_000),
                ],
            };
            seed_payload.rebuild_merkle_root();
            let block1 = (seed_payload).clone();
            let hash1 = block1.hash();
            system
                .persist_block_with_execution_mode(block1, mode)
                .expect("seed block");

            let mut vm_script = ScriptBuilder::new();
            vm_script
                .emit_push_int(7)
                .emit_push_int(11)
                .emit_opcode(OpCode::ADD)
                .emit_opcode(OpCode::DROP)
                .emit_opcode(OpCode::RET);

            let mut header = Header::new();
            header.set_index(2);
            header.set_prev_hash(hash1);
            header.set_next_consensus(UInt160::zero());
            header.set_timestamp(1_700_000_015_000);
            header.witness = Witness::new();
            let mut mixed = neo_protocol::payloads::Block {
                header,
                transactions: vec![
                    make_gas_tx(10, alice, bob, 1_000_000_000),
                    make_script_tx(11, alice, vec![OpCode::RET.byte()]),
                    make_script_tx(12, alice, vm_script.to_array()),
                    make_gas_tx(13, bob, carol, 400_000_000), // depends on tx 0!
                    make_gas_tx(14, alice, carol, 0),         // zero-amount transfer
                    make_gas_tx(15, alice, alice, 50_000),    // self-transfer
                    make_gas_tx(16, bob, alice, 9_999_999_999), // insufficient -> must FAULT
                ],
            };
            mixed.rebuild_merkle_root();
            let receipts = system
                .persist_block_with_receipts_and_execution_mode((mixed).clone(), mode)
                .expect("persist mixed block");
            let gas = GasToken::new();
            let cache = system.store_cache();
            let balances = (
                gas.balance_of_snapshot(cache.data_cache(), &alice)
                    .expect("alice"),
                gas.balance_of_snapshot(cache.data_cache(), &bob)
                    .expect("bob"),
                gas.balance_of_snapshot(cache.data_cache(), &carol)
                    .expect("carol"),
            );
            let fast_stats = system.execution_stats.fast_path_snapshot();
            let summary: Vec<(TriggerType, VmState, i64, usize)> = receipts
                .into_iter()
                .map(|e| (e.trigger, e.vm_state, e.gas_consumed, e.notifications.len()))
                .collect();
            system.shutdown().await.expect("shutdown");
            (summary, balances, fast_stats)
        }
    };

    let (canon_serial, canon_bal, _) = run_case(ExecutionMode::Canonical, false).await;
    let (auto_serial, auto_s_bal, auto_s_stats) = run_case(ExecutionMode::Auto, false).await;
    let (auto_parallel, auto_p_bal, auto_p_stats) = run_case(ExecutionMode::Auto, true).await;

    assert_eq!(
        auto_serial, canon_serial,
        "Auto serial mixed block must match Canonical receipt-for-receipt"
    );
    assert_eq!(
        auto_s_bal, canon_bal,
        "Auto serial mixed block balances must match Canonical"
    );
    assert_eq!(
        auto_parallel, canon_serial,
        "Auto parallel mixed block must match Canonical receipt-for-receipt"
    );
    assert_eq!(
        auto_p_bal, canon_bal,
        "Auto parallel mixed block balances must match Canonical"
    );
    assert!(
        auto_s_stats.direct_halts >= 4,
        "mixed block serial Auto should direct-dispatch eligible GAS transfers, got {auto_s_stats:?}"
    );
    assert!(
        auto_p_stats.direct_halts >= 4,
        "mixed block parallel Auto should direct-dispatch eligible GAS transfers, got {auto_p_stats:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pruned_path_state_service_matches_archive_roots_proofs_and_recovers_after_restart() {
    struct SharedMemoryProvider(Arc<MemoryStore>);

    impl StoreProvider for SharedMemoryProvider {
        fn name(&self) -> &str {
            "SharedMemory"
        }

        fn get_store(&self, _path: &str) -> StorageResult<Arc<dyn Store>> {
            Ok(Arc::clone(&self.0) as Arc<dyn Store>)
        }
    }

    let settings = ProtocolSettings::testnet();
    let archive_cfg = crate::state_service::StateServiceSettings {
        full_state: true,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: crate::state_service::UnhandledExceptionPolicy::StopPlugin,
    };
    let pruned_cfg = crate::state_service::StateServiceSettings {
        full_state: false,
        ..archive_cfg.clone()
    };

    let archive_store = Arc::new(MemoryStore::new());
    let pruned_store = Arc::new(MemoryStore::new());

    let archive_system = NeoSystem::new_with_state_service(
        settings.clone(),
        Some(Arc::new(SharedMemoryProvider(Arc::clone(&archive_store)))),
        None,
        Some(archive_cfg),
    )
    .expect("archive system");
    let pruned_system = NeoSystem::new_with_state_service(
        settings.clone(),
        Some(Arc::new(SharedMemoryProvider(Arc::clone(&pruned_store)))),
        None,
        Some(pruned_cfg.clone()),
    )
    .expect("pruned system");

    let make_empty = |index: u32, prev_hash: UInt256| -> Block {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(1_700_000_000_000 + u64::from(index) * 15_000);
        header.witness = Witness::new();
        let mut payload = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        payload.rebuild_merkle_root();
        (payload).clone()
    };

    let bft_account = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient_a = UInt160::from_bytes(&[0x71u8; 20]).expect("recipient_a");
    let recipient_b = UInt160::from_bytes(&[0x72u8; 20]).expect("recipient_b");

    let mut all_blocks = Vec::with_capacity(35);
    let mut prev_hash = archive_system.genesis_block().hash();
    for h in 1..=35u32 {
        let block = if matches!(h, 2 | 27 | 32) {
            let to = if h == 27 { recipient_b } else { recipient_a };
            let mut payload =
                transfer_block(&archive_system, bft_account, to, 1_000_000, bft_account);
            payload.header.set_index(h);
            payload.header.set_prev_hash(prev_hash);
            payload
                .header
                .set_timestamp(1_700_000_000_000 + u64::from(h) * 15_000);
            payload.transactions[0].set_nonce(h);
            payload.rebuild_merkle_root();
            (payload).clone()
        } else {
            make_empty(h, prev_hash)
        };
        prev_hash = block.hash();
        all_blocks.push(block);
    }

    // Persist blocks 1..=30 using both single-block and batch paths (crossing committee refresh at 21).
    for block in &all_blocks[0..5] {
        archive_system
            .persist_block(block.clone())
            .expect("archive single");
        pruned_system
            .persist_block(block.clone())
            .expect("pruned single");
    }
    assert_eq!(
        archive_system
            .persist_block_batch(all_blocks[5..30].to_vec())
            .expect("archive batch"),
        25
    );
    assert_eq!(
        pruned_system
            .persist_block_batch(all_blocks[5..30].to_vec())
            .expect("pruned batch"),
        25
    );

    let archive_handlers = archive_system
        .state_commit_handlers()
        .expect("archive handlers");
    let pruned_handlers = pruned_system
        .state_commit_handlers()
        .expect("pruned handlers");
    assert!(archive_handlers.is_full_state());
    assert!(!pruned_handlers.is_full_state());

    for h in 0..=30u32 {
        let a_root = archive_handlers.get_state_root(h).expect("archive root");
        let p_root = pruned_handlers.get_state_root(h).expect("pruned root");
        assert_eq!(
            p_root.root_hash, a_root.root_hash,
            "pruned vs archive StateRoot mismatch at height {h}"
        );
    }

    let gas_hash = GasToken::new().hash();
    let supply_key = GasToken::raw_total_supply_key();
    let tip30 = archive_handlers
        .get_state_root(30)
        .expect("tip 30")
        .root_hash;
    let hist1 = archive_handlers
        .get_state_root(1)
        .expect("hist 1")
        .root_hash;

    let a_proof = crate::state_service::proofs::get_proof(
        &archive_system.store_cache(),
        tip30,
        &gas_hash,
        &supply_key[4..],
    )
    .expect("archive tip proof");
    let p_proof = crate::state_service::proofs::get_proof(
        &pruned_system.store_cache(),
        tip30,
        &gas_hash,
        &supply_key[4..],
    )
    .expect("pruned tip proof");
    assert_eq!(
        crate::state_service::proofs::verify_proof(tip30, &p_proof).expect("verify pruned proof"),
        crate::state_service::proofs::verify_proof(tip30, &a_proof).expect("verify archive proof"),
    );

    // Archive proves historical root 1; pruned rejects it with UnknownStateRoot.
    assert!(
        crate::state_service::proofs::get_proof(
            &archive_system.store_cache(),
            hist1,
            &gas_hash,
            &supply_key[4..],
        )
        .is_ok()
    );
    let hist_err = crate::state_service::proofs::get_proof(
        &pruned_system.store_cache(),
        hist1,
        &gas_hash,
        &supply_key[4..],
    )
    .expect_err("pruned store must reject historical root");
    assert!(
        matches!(
            hist_err,
            crate::state_service::StateProofError::UnknownStateRoot
        ),
        "expected UnknownStateRoot, got {hist_err:?}"
    );

    // Verify physical storage layout: pruned store uses 0xf1 path keys (zero 0xf0 hash keys)
    // and stores strictly fewer MPT entries than archive mode.
    let count_prefix = |store: &MemoryStore, prefix: u8| -> usize {
        let p = crate::state_service::record_schema::trie_node_key(&[prefix]);
        store.find(Some(&p), SeekDirection::Forward).count()
    };
    let archive_hash_nodes = count_prefix(&archive_store, neo_mpt::NODE_KEY_PREFIX);
    let pruned_hash_nodes = count_prefix(&pruned_store, neo_mpt::NODE_KEY_PREFIX);
    let pruned_path_nodes = count_prefix(&pruned_store, neo_mpt::PATH_NODE_KEY_PREFIX);
    assert_eq!(
        pruned_hash_nodes, 0,
        "pruned mode must not emit 0xf0 hash nodes"
    );
    assert!(
        pruned_path_nodes > 0,
        "pruned mode must persist 0xf1 path nodes"
    );
    assert!(
        pruned_path_nodes < archive_hash_nodes,
        "pruned path nodes ({pruned_path_nodes}) should be strictly fewer than archive hash nodes ({archive_hash_nodes})"
    );

    // Cold restart on the exact same pruned store, then continue persisting single + batch blocks.
    pruned_system.shutdown().await.expect("pruned shutdown");
    let reopened_pruned = NeoSystem::new_with_state_service(
        settings,
        Some(Arc::new(SharedMemoryProvider(Arc::clone(&pruned_store)))),
        None,
        Some(pruned_cfg),
    )
    .expect("reopen pruned system");
    let reopened_handlers = reopened_pruned
        .state_commit_handlers()
        .expect("reopened handlers");
    assert_eq!(
        reopened_handlers.current_root_hash(),
        Some(tip30),
        "reopened pruned system must recover height-30 root hash"
    );

    // Height 31 (empty right after restart), 32 (transfer), 33..=35 (batch).
    for block in &all_blocks[30..32] {
        archive_system
            .persist_block(block.clone())
            .expect("archive post-restart single");
        reopened_pruned
            .persist_block(block.clone())
            .expect("pruned post-restart single");
    }
    assert_eq!(
        archive_system
            .persist_block_batch(all_blocks[32..35].to_vec())
            .expect("archive post-restart batch"),
        3
    );
    assert_eq!(
        reopened_pruned
            .persist_block_batch(all_blocks[32..35].to_vec())
            .expect("pruned post-restart batch"),
        3
    );

    for h in 31..=35u32 {
        let a_root = archive_handlers.get_state_root(h).expect("archive root");
        let p_root = reopened_handlers.get_state_root(h).expect("pruned root");
        assert_eq!(
            p_root.root_hash, a_root.root_hash,
            "post-restart pruned vs archive StateRoot mismatch at height {h}"
        );
    }

    let tip35 = archive_handlers
        .get_state_root(35)
        .expect("tip 35")
        .root_hash;
    let a_proof35 = crate::state_service::proofs::get_proof(
        &archive_system.store_cache(),
        tip35,
        &gas_hash,
        &supply_key[4..],
    )
    .expect("archive tip 35 proof");
    let p_proof35 = crate::state_service::proofs::get_proof(
        &reopened_pruned.store_cache(),
        tip35,
        &gas_hash,
        &supply_key[4..],
    )
    .expect("pruned tip 35 proof");
    assert_eq!(
        crate::state_service::proofs::verify_proof(tip35, &p_proof35).expect("verify pruned 35"),
        crate::state_service::proofs::verify_proof(tip35, &a_proof35).expect("verify archive 35"),
    );

    archive_system.shutdown().await.expect("archive shutdown");
    reopened_pruned
        .shutdown()
        .await
        .expect("reopened pruned shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_import_past_window_reanchors_for_online_p2p_handoff() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let jump = neo_execution::ledger::DEFAULT_BLOCK_CACHE_CAPACITY as u32 + 12;
    let mut prev_hash = system.genesis_block().hash();

    let mut offline_blocks = Vec::with_capacity(jump as usize);
    for index in 1..=jump {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index));
        header.witness = Witness::new();
        let block = neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        };
        prev_hash = block.hash();
        offline_blocks.push(Arc::new(block));
    }

    system
        .persist_block_batch_arcs_without_runtime_cache(offline_blocks)
        .expect("offline batch import past window");

    // Simulate pre-reanchor stale HeaderCache holding only genesis.
    assert!(
        system
            .context()
            .header_cache()
            .add(system.genesis_block().header.clone())
    );
    assert_eq!(
        system.context().header_cache().last().map(|h| h.index()),
        Some(0)
    );

    system
        .reanchor_runtime_caches_to_store_tip()
        .expect("reanchor runtime caches to persisted tip");

    assert_eq!(system.current_block_index(), jump);
    assert_eq!(
        system.context().ledger_handle().block_hash_at(jump),
        Some(prev_hash)
    );
    assert_eq!(
        system.context().header_cache().last().map(|h| h.index()),
        Some(jump)
    );
    assert_eq!(system.context().header_cache().count(), 1);

    // Next online header & block must be accepted contiguously without stalling.
    let mut next_header = Header::new();
    next_header.set_index(jump + 1);
    next_header.set_prev_hash(prev_hash);
    next_header.set_next_consensus(UInt160::zero());
    next_header.set_timestamp(u64::from(jump + 1));
    next_header.witness = Witness::new();
    assert!(system.context().header_cache().add(next_header.clone()));

    let next_block = neo_protocol::payloads::Block {
        header: next_header,
        transactions: Vec::new(),
    };
    let next_hash = next_block.hash();
    system
        .persist_block(next_block)
        .expect("online persist after reanchor");
    assert_eq!(system.current_block_index(), jump + 1);
    assert_eq!(
        system.context().ledger_handle().block_hash_at(jump + 1),
        Some(next_hash)
    );

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn state_root_session_zero_block_handoff_under_event_bus_does_not_poison_on_block_zero_failure()
 {
    let settings = ProtocolSettings::testnet();
    let state_settings = crate::state_service::StateServiceSettings {
        full_state: true,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopPlugin,
    };
    let system =
        NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_settings))
            .expect("state-service system");
    system.set_execution_mode(ExecutionMode::Auto);

    // Subscribing forces `needs_executed == true` while StateService remains
    // the sole active committing handler (`sole_state_handlers.is_some()`).
    let _rx = system.event_bus().subscribe_application_executed();

    let unfunded = UInt160::from_bytes(&[0x77u8; 20]).expect("unfunded");
    let recipient = UInt160::from_bytes(&[0x88u8; 20]).expect("recipient");
    let failing_tx_block = transfer_block(&system, unfunded, recipient, 1_000_000, unfunded);
    let mut header2 = Header::new();
    header2.set_index(2);
    header2.set_prev_hash(failing_tx_block.hash());
    header2.set_next_consensus(UInt160::zero());
    header2.set_timestamp(2);
    header2.witness = Witness::new();
    let mut block2 = neo_protocol::payloads::Block {
        header: header2,
        transactions: Vec::new(),
    };
    block2.rebuild_merkle_root();

    let err = expect_err(system.persist_block_batch(vec![failing_tx_block, block2]));
    assert!(
        !err.is_empty(),
        "unfunded transfer block must fail persistence"
    );
    assert!(
        !system.is_persistence_poisoned(),
        "0-block state-root session handoff followed by a clean block-0 failure must not poison persistence"
    );

    // Subsequent valid persistence must continue cleanly on the same instance.
    let mut valid_header = Header::new();
    valid_header.set_index(1);
    valid_header.set_prev_hash(system.genesis_block().hash());
    valid_header.set_next_consensus(UInt160::zero());
    valid_header.set_timestamp(1);
    valid_header.witness = Witness::new();
    let mut valid_block = neo_protocol::payloads::Block {
        header: valid_header,
        transactions: Vec::new(),
    };
    valid_block.rebuild_merkle_root();
    system
        .persist_block(valid_block)
        .expect("system must still persist valid blocks after clean block-0 failure");
    assert_eq!(system.current_block_index(), 1);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn single_block_fast_path_passes_empty_receipts_to_opt_out_handler() {
    struct ReceiptLenProbe {
        needs_receipts: bool,
        observed: Mutex<Vec<(u32, usize)>>,
    }

    impl crate::events::handlers::CommittingHandler for ReceiptLenProbe {
        fn run_during_fast_sync(&self) -> bool {
            true
        }

        fn needs_execution_receipts(&self) -> bool {
            self.needs_receipts
        }

        fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
            false
        }

        fn blockchain_committing_handler(
            &self,
            _system: Option<&NeoSystem>,
            block: &Block,
            _snapshot: &PersistenceDataCache,
            application_executed_list: &[ApplicationExecuted],
        ) {
            self.observed
                .lock()
                .push((block.index(), application_executed_list.len()));
        }
    }

    let settings = ProtocolSettings::testnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("system");
    system.set_execution_mode(ExecutionMode::Auto);

    let opt_out = Arc::new(ReceiptLenProbe {
        needs_receipts: false,
        observed: Mutex::new(Vec::new()),
    });
    let consumer = Arc::new(ReceiptLenProbe {
        needs_receipts: true,
        observed: Mutex::new(Vec::new()),
    });
    let opt_out_h: Arc<dyn crate::events::handlers::CommittingHandler + Send + Sync> =
        opt_out.clone();
    let consumer_h: Arc<dyn crate::events::handlers::CommittingHandler + Send + Sync> =
        consumer.clone();
    system
        .register_committing_handler(opt_out_h)
        .expect("register opt-out handler");
    system
        .register_committing_handler(consumer_h)
        .expect("register consumer handler");

    // Height 1: empty block via single-block empty fast path.
    let mut header1 = Header::new();
    header1.set_index(1);
    header1.set_prev_hash(system.genesis_block().hash());
    header1.set_next_consensus(UInt160::zero());
    header1.set_timestamp(1);
    header1.witness = Witness::new();
    let mut empty_block = Block {
        header: header1,
        transactions: Vec::new(),
    };
    empty_block.rebuild_merkle_root();
    let empty_hash = empty_block.hash();
    let receipts1 = system
        .persist_block_with_receipts(empty_block)
        .expect("empty block fast path");
    assert_eq!(receipts1.len(), 2);

    // Height 2: simple GAS transfer block via single-block simple-tx fast path.
    let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x42u8; 20]).expect("recipient");
    let mut tx_block = transfer_block(&system, sender, recipient, 1_000_000, sender);
    tx_block.header.set_index(2);
    tx_block.header.set_prev_hash(empty_hash);
    tx_block.header.set_timestamp(2);
    tx_block.rebuild_merkle_root();
    let receipts2 = system
        .persist_block_with_receipts(tx_block)
        .expect("simple-tx fast path");
    assert_eq!(receipts2.len(), 3);

    assert_eq!(
        *opt_out.observed.lock(),
        vec![(1, 0), (2, 0)],
        "opt-out handler must receive &[] on single-block fast paths, matching CommittingParticipant::precommit"
    );
    assert_eq!(
        *consumer.observed.lock(),
        vec![(1, 2), (2, 3)],
        "receipt-consuming handler must receive synthesised receipts on single-block fast paths"
    );

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn simple_tx_fast_path_state_reads_match_canonical_single_and_batch() {
    let settings = ProtocolSettings::testnet();
    let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x55u8; 20]).expect("recipient");

    // Helper to build a deterministic 4-block sequence:
    // 1: empty, 2: GAS transfer to new recipient, 3: GAS transfer to existing recipient, 4: empty.
    let build_blocks = |system: &NeoSystem| -> Vec<Block> {
        let b1 = empty_block_at(1, system.genesis_block().hash());
        let h1 = b1.hash();

        let mut b2 = transfer_block(system, sender, recipient, 2_000_000, sender);
        b2.header.set_index(2);
        b2.header.set_prev_hash(h1);
        b2.header.set_timestamp(2);
        b2.rebuild_merkle_root();
        let h2 = b2.hash();

        let mut b3 = transfer_block(system, sender, recipient, 1_500_000, sender);
        b3.header.set_index(3);
        b3.header.set_prev_hash(h2);
        b3.header.set_timestamp(3);
        b3.rebuild_merkle_root();
        let h3 = b3.hash();

        let b4 = empty_block_at(4, h3);
        vec![b1, b2, b3, b4]
    };

    let run_mode = |mode: ExecutionMode, batched: bool| {
        let settings = settings.clone();
        async move {
            let system = NeoSystem::new(settings, None, None).expect("system");
            system.set_execution_mode(mode);
            system.state_reads().set_enabled(true);
            let blocks = build_blocks(&system);
            if batched {
                system
                    .persist_block_batch(blocks)
                    .expect("persist_block_batch");
            } else {
                for block in blocks {
                    system.persist_block(block).expect("persist_block");
                }
            }
            let direct_attempts = system
                .execution_stats()
                .fast_path_snapshot()
                .direct_attempts;
            let reads: Vec<(u32, Option<Vec<(Vec<u8>, Vec<u8>)>>)> = (1..=4u32)
                .map(|h| {
                    let entry = system.state_reads().get_block(h).map(|e| e.reads.clone());
                    (h, entry)
                })
                .collect();
            system.shutdown().await.expect("shutdown");
            (direct_attempts, reads)
        }
    };

    let (_, canonical_single) = run_mode(ExecutionMode::Canonical, false).await;
    let (auto_single_attempts, auto_single) = run_mode(ExecutionMode::Auto, false).await;
    let (auto_batch_attempts, auto_batch) = run_mode(ExecutionMode::Auto, true).await;

    assert!(
        auto_single_attempts >= 2,
        "Auto single-block path must execute SimpleTxFastState when state_reads is enabled (got {auto_single_attempts})"
    );
    assert!(
        auto_batch_attempts >= 2,
        "Auto batch path must execute SimpleTxFastState when state_reads is enabled (got {auto_batch_attempts})"
    );
    assert_eq!(
        auto_single, canonical_single,
        "Auto single-block state_reads must match Canonical bit-for-bit"
    );
    assert_eq!(
        auto_batch, canonical_single,
        "Auto batch state_reads must match Canonical bit-for-bit"
    );
}

#[tokio::test]
async fn default_committed_handler_sees_fast_batch_runtime_cache() {
    use std::sync::{Arc, Mutex};
    struct Observer(Mutex<Vec<(u32, u32)>>);
    impl crate::events::handlers::CommittedHandler for Observer {
        fn blockchain_committed_handler(&self, system: Option<&NeoSystem>, block: &Block) {
            let tip = system.map_or(0, NeoSystem::current_block_index);
            self.0.lock().unwrap().push((block.index(), tip));
        }
    }

    let settings = ProtocolSettings::default_settings();
    let system = NeoSystem::new(settings, None, None).expect("system");
    let observer = Arc::new(Observer(Mutex::new(Vec::new())));
    system
        .register_committed_handler(observer.clone())
        .expect("register committed handler");

    let h0 = system.genesis_block().hash();
    let b1 = empty_block_at(1, h0);
    let b2 = empty_block_at(2, b1.hash());
    system.persist_block_batch(vec![b1, b2]).expect("batch");

    assert_eq!(system.current_block_index(), 2);
    assert_eq!(*observer.0.lock().unwrap(), vec![(1, 2), (2, 2)]);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn commit_fast_batch_flushes_deferred_blocks() {
    let settings = ProtocolSettings::default_settings();
    let system = NeoSystem::new(settings, None, None).expect("system");
    let context = system.context();
    let h0 = system.genesis_block().hash();
    let b1 = empty_block_at(1, h0);
    let h1 = b1.hash();
    let b2 = empty_block_at(2, h1);
    let h2 = b2.hash();

    let store =
        crate::neo_system::persistence::snapshot_store::SystemSnapshotStore::for_block_batch(
            system.store(),
            None,
            2,
        );
    let batch = store.block_batch().expect("block batch");
    let block_snapshot = batch.open_logical_snapshot();
    let mut deferred = vec![(h1, b1)];
    let mut staged = Vec::new();
    let mut state_advanced = false;
    system
        .commit_fast_batch_logical_block(
            &context,
            batch.as_ref(),
            &block_snapshot,
            b2,
            h2,
            &[],
            &mut staged,
            false,
            true,
            false,
            false,
            &mut deferred,
            &mut state_advanced,
        )
        .expect("commit fast batch logical block");

    assert!(deferred.is_empty(), "deferred blocks must be flushed first");
    assert!(
        state_advanced,
        "flushing runtime cache must mark state_advanced"
    );
    assert_eq!(system.current_block_index(), 2);
    let ledger = context.ledger_handle();
    assert_eq!(ledger.block_hash_at(1), Some(h1));
    assert_eq!(ledger.block_hash_at(2), Some(h2));
    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn fallback_session_error_poisons_system() {
    let settings = ProtocolSettings::testnet();
    let mem = MemoryStore::new();
    let provider1: Arc<dyn StoreProvider> = Arc::new(FlakyStoreProvider {
        store: FlakyStore {
            inner: mem.clone(),
            fail_commits: Arc::new(AtomicBool::new(false)),
        },
    });
    let state_settings = crate::state_service::StateServiceSettings {
        full_state: true,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopPlugin,
    };
    let system1 = NeoSystem::new_with_state_service(
        settings.clone(),
        Some(provider1),
        None,
        Some(state_settings.clone()),
    )
    .expect("state-service system");
    let genesis_hash = system1.genesis_block().hash();
    system1.shutdown().await.expect("shutdown");

    let provider2: Arc<dyn StoreProvider> = Arc::new(FlakyStoreProvider {
        store: FlakyStore {
            inner: mem.clone(),
            fail_commits: Arc::new(AtomicBool::new(false)),
        },
    });
    let system = NeoSystem::new_with_state_service(
        settings.clone(),
        Some(provider2),
        None,
        Some(state_settings),
    )
    .expect("reopened state-service system");
    system.set_execution_mode(ExecutionMode::Auto);

    // Delete all genesis MPT nodes AFTER reopen so startup recovery passes with
    // `current_root_node == None` and empty `node_cache`, then `trie.apply_changes`
    // fails inside `session.advance_block_changes` AFTER `b1` advances `LedgerContext`.
    let mut node_prefix = Vec::with_capacity(5);
    node_prefix.extend_from_slice(&i32::MIN.to_le_bytes());
    node_prefix.push(crate::state_service::commit_handlers::PREFIX_TRIE_NODE);
    let keys: Vec<Vec<u8>> = mem
        .snapshot()
        .find(Some(&node_prefix), SeekDirection::Forward)
        .map(|(k, _)| k)
        .collect();
    assert!(!keys.is_empty(), "expected genesis trie nodes");
    let mut writable = mem.clone();
    for k in keys {
        writable.delete(k).expect("delete trie node");
    }

    let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
    let mut script = ScriptBuilder::new();
    script
        .emit_push_int(1)
        .emit_push_int(2)
        .emit_opcode(OpCode::ADD)
        .emit_opcode(OpCode::DROP)
        .emit_opcode(OpCode::RET);
    let mut tx = Transaction::new();
    tx.set_nonce(1);
    tx.set_system_fee(100_000_000);
    tx.set_network_fee(10_000);
    tx.set_valid_until_block(100);
    tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_witnesses(vec![Witness::new()]);
    tx.set_script(script.to_array());

    let mut header1 = Header::new();
    header1.set_index(1);
    header1.set_prev_hash(genesis_hash);
    header1.set_next_consensus(UInt160::zero());
    header1.set_timestamp(1_700_000_000_000);
    header1.witness = Witness::new();
    let mut b1 = Block {
        header: header1,
        transactions: vec![tx],
    };
    b1.rebuild_merkle_root();
    let b2 = empty_block_at(2, b1.hash());

    let err = expect_err(system.persist_block_batch(vec![b1, b2]));
    assert!(
        err.contains("MPT batch update failed"),
        "unexpected error: {err}"
    );
    assert!(
        system.is_persistence_poisoned(),
        "advance_block_changes failure after fallback persist must poison persistence"
    );
    let follow_err = expect_err(system.persist_block(empty_block_at(1, genesis_hash)));
    assert!(
        follow_err.to_lowercase().contains("poisoned"),
        "unexpected follow-up error: {follow_err}"
    );
    system.shutdown().await.expect("shutdown");
}
