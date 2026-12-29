//! Differential tests for direct native NEP-17 dispatch versus the canonical VM.

use neo_cryptography::Hex;
use neo_execution::application_engine::{
    ApplicationEngine, CanonicalVerificationSource, EngineNativeServices, ExecutionMode,
    ExecutionRequest, ExecutionStrategy, NativeStateReader, Nep17Parser, TEST_MODE_GAS,
    TransferParams, execute_application_script, parse_trivial_ret_script,
};
use neo_execution::native::NativeHelpers;
use neo_execution::{ContractState, CoreError, CoreResult};
use neo_execution::{GasToken, NativeContract, NeoToken};
use neo_primitives::{CallFlags, TriggerType, UInt160, Verifiable, WitnessScope};
use neo_protocol::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block, Header, Transaction, Witness};
use neo_protocol::signer::Signer;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{OpCode, ScriptBuilder, VmState};
use num_bigint::BigInt;
use std::sync::Arc;

fn block() -> Block {
    Block::from_parts(
        Header::from_parts(
            0,
            Default::default(),
            Default::default(),
            1_468_595_301_000,
            0,
            1,
            0,
            UInt160::zero(),
            Witness::empty(),
            None,
        ),
        vec![],
    )
}

fn transfer_script(contract: UInt160, from: UInt160, to: UInt160, amount: i64) -> Vec<u8> {
    let mut builder = ScriptBuilder::new();
    builder.emit_opcode(OpCode::PUSHNULL);
    builder.emit_push_int(amount);
    builder.emit_push(&to.to_bytes());
    builder.emit_push(&from.to_bytes());
    builder.emit_push_int(4);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(CallFlags::ALL.bits() as i64);
    builder.emit_push(b"transfer");
    builder.emit_push(&contract.to_bytes());
    builder.emit_syscall("System.Contract.Call").unwrap();
    builder.emit_opcode(OpCode::ASSERT);
    builder.to_array()
}

fn transaction(script: &[u8], witness: UInt160) -> Arc<dyn Verifiable> {
    let mut transaction = Transaction::new();
    transaction.set_script(script.to_vec());
    transaction.set_signers(vec![Signer::new(witness, WitnessScope::CALLED_BY_ENTRY)]);
    Arc::new(transaction)
}

fn make_engine_with_services(
    container: Option<Arc<dyn Verifiable>>,
    snapshot: Arc<PersistenceDataCache>,
    services: EngineNativeServices,
) -> ApplicationEngine {
    ApplicationEngine::new_with_shared_block(
        TriggerType::Application,
        container,
        snapshot,
        Some(Arc::new(block())),
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        services,
    )
    .expect("application engine")
}

fn make_engine(
    container: Option<Arc<dyn Verifiable>>,
    snapshot: Arc<PersistenceDataCache>,
) -> ApplicationEngine {
    make_engine_with_services(
        container,
        snapshot,
        neo_execution::composition::default_native_services(),
    )
}

/// Genesis bootstrap settings: `ProtocolSettings::default()` ships an empty
/// standby committee, so only a populated network profile mints the genesis
/// supply through `NeoToken::initialize`.
fn genesis_settings() -> ProtocolSettings {
    ProtocolSettings::mainnet()
}

fn make_engine_with_settings(
    container: Option<Arc<dyn Verifiable>>,
    snapshot: Arc<PersistenceDataCache>,
    settings: ProtocolSettings,
) -> ApplicationEngine {
    ApplicationEngine::new_with_shared_block(
        TriggerType::Application,
        container,
        snapshot,
        Some(Arc::new(block())),
        settings,
        TEST_MODE_GAS,
        None,
        neo_execution::composition::default_native_services(),
    )
    .expect("application engine")
}

fn seed_native_contract_states(snapshot: &PersistenceDataCache, settings: &ProtocolSettings) {
    let gas = GasToken::new();
    let neo = NeoToken::new();
    for (hash, state) in [
        (
            gas.hash(),
            gas.contract_state_with(&|hf, h| settings.is_hardfork_enabled(hf, h), 0),
        ),
        (
            neo.hash(),
            neo.contract_state_with(&|hf, h| settings.is_hardfork_enabled(hf, h), 0),
        ),
    ] {
        if let Some(state) = state {
            let bytes = neo_vm::BinarySerializer::serialize_stack_value(
                &state.to_stack_value(),
                &neo_vm::ExecutionEngineLimits::default(),
            )
            .expect("serialize native contract state");
            snapshot.add(
                neo_storage::StorageKey::new(
                    neo_execution::ContractManagement::ID,
                    neo_execution::ContractManagement::contract_storage_key(&hash),
                ),
                neo_storage::StorageItem::from_bytes(bytes),
            );
        }
    }
}

fn funded_snapshot(gas: &GasToken, account: UInt160, amount: i64) -> Arc<PersistenceDataCache> {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    seed_native_contract_states(snapshot.as_ref(), &ProtocolSettings::default());
    let mut engine = make_engine(None, Arc::clone(&snapshot));
    gas.mint(&mut engine, &account, &BigInt::from(amount), false)
        .expect("fund test account");
    snapshot
}

#[derive(Debug)]
struct ExecutionObservation {
    state: VmState,
    fee: i64,
    exception: Option<String>,
    result_stack: String,
    notifications: String,
    logs: String,
    storage: Vec<(Vec<u8>, String, String)>,
}

fn observe(engine: &ApplicationEngine) -> ExecutionObservation {
    let mut storage: Vec<_> = engine
        .original_snapshot_cache()
        .tracked_items()
        .into_iter()
        .map(|(key, entry)| {
            (
                key.to_array(),
                format!("{:?}", entry.state),
                Hex::encode(entry.item.to_value()),
            )
        })
        .collect();
    storage.sort_by(|left, right| left.0.cmp(&right.0));
    ExecutionObservation {
        state: engine.state(),
        fee: engine.fee_consumed(),
        exception: engine.fault_exception().map(str::to_owned),
        result_stack: format!("{:?}", engine.result_stack().to_vec()),
        notifications: format!("{:?}", engine.notifications()),
        logs: format!("{:?}", engine.logs()),
        storage,
    }
}

fn assert_direct_matches_canonical(
    params: &TransferParams,
    script: &[u8],
    container: Arc<dyn Verifiable>,
    snapshot: Arc<PersistenceDataCache>,
) -> (ExecutionObservation, ExecutionObservation) {
    let canonical_snapshot = Arc::new(snapshot.fork_isolated());
    let direct_snapshot = Arc::new(snapshot.fork_isolated());
    let mut canonical = make_engine(
        Some(Arc::clone(&container)),
        Arc::clone(&canonical_snapshot),
    );
    canonical
        .load_script(script.to_vec(), CallFlags::ALL, None)
        .unwrap();
    let canonical_state = canonical.execute_allow_fault();
    assert_eq!(canonical_state, canonical.state());

    let mut direct = make_engine(Some(container), Arc::clone(&direct_snapshot));
    direct
        .load_script(script.to_vec(), CallFlags::ALL, None)
        .unwrap();
    assert!(direct.can_execute_direct_nep17_transfer(params));
    let direct_state = direct.execute_direct_nep17_transfer(params);
    assert_eq!(direct_state, direct.state());

    let canonical_observation = observe(&canonical);
    let direct_observation = observe(&direct);
    assert_eq!(canonical_observation.state, direct_observation.state);
    assert_eq!(canonical_observation.fee, direct_observation.fee);
    assert_eq!(
        canonical.instructions_executed(),
        direct.instructions_executed(),
        "direct dispatch must charge the instruction count canonical execution charges"
    );
    assert_eq!(
        canonical_observation.exception,
        direct_observation.exception
    );
    assert_eq!(
        canonical_observation.result_stack,
        direct_observation.result_stack
    );
    assert_eq!(
        canonical_observation.notifications,
        direct_observation.notifications
    );
    assert_eq!(canonical_observation.logs, direct_observation.logs);
    assert_eq!(canonical_observation.storage, direct_observation.storage);
    (canonical_observation, direct_observation)
}

#[test]
fn successful_gas_transfer_has_exact_receipt_and_storage_parity() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[1; 20]).unwrap();
    let to = UInt160::from_bytes(&[2; 20]).unwrap();
    let script = transfer_script(gas.hash(), from, to, 1000);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();
    let snapshot = funded_snapshot(&gas, from, 10_000);
    let (canonical, _) = assert_direct_matches_canonical(
        &params,
        &script,
        transaction(&script, from),
        Arc::clone(&snapshot),
    );
    assert_eq!(canonical.state, VmState::HALT);
    assert!(canonical.notifications.contains("Transfer"));
    assert_eq!(
        gas.balance_of_snapshot(snapshot.as_ref(), &from)
            .expect("from balance"),
        BigInt::from(10_000)
    );
}

#[test]
fn zero_and_self_transfers_match_canonical() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[3; 20]).unwrap();
    let to = UInt160::from_bytes(&[4; 20]).unwrap();
    for (recipient, amount) in [(to, 0), (from, 25)] {
        let script = transfer_script(gas.hash(), from, recipient, amount);
        let params = Nep17Parser::parse_transfer_script(&script).unwrap();
        let snapshot = funded_snapshot(&gas, from, 1000);
        let (canonical, _) =
            assert_direct_matches_canonical(&params, &script, transaction(&script, from), snapshot);
        assert_eq!(canonical.state, VmState::HALT);
    }
}

#[test]
fn negative_insufficient_and_wrong_witness_match_fault_or_assert_semantics() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[5; 20]).unwrap();
    let to = UInt160::from_bytes(&[6; 20]).unwrap();
    let stranger = UInt160::from_bytes(&[7; 20]).unwrap();
    for (amount, witness, expected) in [
        (-1, from, VmState::FAULT),
        (1001, from, VmState::FAULT),
        (10, stranger, VmState::FAULT),
    ] {
        let script = transfer_script(gas.hash(), from, to, amount);
        let params = Nep17Parser::parse_transfer_script(&script).unwrap();
        let snapshot = funded_snapshot(&gas, from, 1000);
        let (canonical, direct) = assert_direct_matches_canonical(
            &params,
            &script,
            transaction(&script, witness),
            snapshot,
        );
        assert_eq!(canonical.state, expected);
        assert_eq!(direct.state, expected);
        assert!(canonical.exception.is_some());
    }
}

#[test]
fn non_native_and_contract_recipient_decline_direct_dispatch() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[8; 20]).unwrap();
    let non_native = UInt160::from_bytes(&[9; 20]).unwrap();
    let script = transfer_script(non_native, from, from, 1);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_engine(None, snapshot);
    engine.load_script(script, CallFlags::ALL, None).unwrap();
    assert!(!engine.can_execute_direct_nep17_transfer(&params));

    let script = transfer_script(gas.hash(), from, gas.hash(), 0);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_engine(None, snapshot);
    engine.load_script(script, CallFlags::ALL, None).unwrap();
    assert!(!engine.can_execute_direct_nep17_transfer(&params));
}

/// Answers one contract hash with a scripted outcome and forwards every other
/// read to the standard snapshot-backed reader.
struct ScriptedContractLookup {
    target: UInt160,
    outcome: ScriptedLookupOutcome,
    inner: Arc<dyn NativeStateReader>,
}

enum ScriptedLookupOutcome {
    /// The hash holds a deployed contract.
    DeployedContract,
    /// The snapshot read fails.
    ReadError,
}

impl NativeStateReader for ScriptedContractLookup {
    fn contract(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> CoreResult<Option<ContractState>> {
        if *hash != self.target {
            return self.inner.contract(snapshot, hash);
        }
        match self.outcome {
            ScriptedLookupOutcome::DeployedContract => Ok(Some(ContractState::new_native(
                1,
                *hash,
                "ScriptedContract".to_string(),
            ))),
            ScriptedLookupOutcome::ReadError => Err(CoreError::invalid_operation(
                "scripted contract lookup failure",
            )),
        }
    }

    fn current_index(&self, snapshot: &PersistenceDataCache) -> CoreResult<u32> {
        self.inner.current_index(snapshot)
    }

    fn is_blocked(&self, snapshot: &PersistenceDataCache, hash: &UInt160) -> CoreResult<bool> {
        self.inner.is_blocked(snapshot, hash)
    }

    fn whitelisted_fee(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
        method: &str,
        param_count: u32,
    ) -> CoreResult<Option<i64>> {
        self.inner
            .whitelisted_fee(snapshot, hash, method, param_count)
    }

    fn oracle_original_signers(
        &self,
        snapshot: &PersistenceDataCache,
        id: u64,
    ) -> CoreResult<Option<Vec<Signer>>> {
        self.inner.oracle_original_signers(snapshot, id)
    }
}

fn engine_with_scripted_lookup(
    script: &[u8],
    witness: UInt160,
    target: UInt160,
    outcome: ScriptedLookupOutcome,
) -> ApplicationEngine {
    let mut services = neo_execution::composition::default_native_services();
    let inner = Arc::clone(&services.state_reader);
    services.state_reader = Arc::new(ScriptedContractLookup {
        target,
        outcome,
        inner,
    });
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    seed_native_contract_states(snapshot.as_ref(), &ProtocolSettings::default());
    let mut engine =
        make_engine_with_services(Some(transaction(script, witness)), snapshot, services);
    engine
        .load_script(script.to_vec(), CallFlags::ALL, None)
        .unwrap();
    engine
}

fn engine_with_instruction_limit(
    script: &[u8],
    witness: UInt160,
    snapshot: Arc<PersistenceDataCache>,
    max_instructions: u64,
) -> ApplicationEngine {
    let mut engine = make_engine(Some(transaction(script, witness)), snapshot);
    let mut limits = *engine.execution_limits();
    limits.max_instructions = max_instructions;
    engine.set_execution_limits(limits);
    engine
        .load_script(script.to_vec(), CallFlags::ALL, None)
        .unwrap();
    engine
}

#[test]
fn contract_sender_declines_direct_dispatch() {
    let gas = GasToken::new();
    let sender = UInt160::from_bytes(&[10; 20]).unwrap();
    let recipient = UInt160::from_bytes(&[11; 20]).unwrap();
    let uninvolved = UInt160::from_bytes(&[12; 20]).unwrap();
    let script = transfer_script(gas.hash(), sender, recipient, 1);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();

    // A contract sender can be re-entered by the GAS reward callbacks the native
    // method triggers, so the transfer stays on the canonical VM.
    let mut contract_sender = engine_with_scripted_lookup(
        &script,
        sender,
        sender,
        ScriptedLookupOutcome::DeployedContract,
    );
    assert!(!contract_sender.can_execute_direct_nep17_transfer(&params));

    // The identical script stays eligible when the deployed contract is
    // uninvolved, so the refusal above is the sender check.
    let mut uninvolved_contract = engine_with_scripted_lookup(
        &script,
        sender,
        uninvolved,
        ScriptedLookupOutcome::DeployedContract,
    );
    assert!(uninvolved_contract.can_execute_direct_nep17_transfer(&params));
}

#[test]
fn recipient_lookup_error_declines_direct_dispatch() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[13; 20]).unwrap();
    let to = UInt160::from_bytes(&[14; 20]).unwrap();
    let uninvolved = UInt160::from_bytes(&[15; 20]).unwrap();
    let script = transfer_script(gas.hash(), from, to, 10);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();

    // "Cannot prove it is an account" is not "it is an account": a failed
    // recipient read declines the acceleration.
    let mut failing_recipient =
        engine_with_scripted_lookup(&script, from, to, ScriptedLookupOutcome::ReadError);
    assert!(!failing_recipient.can_execute_direct_nep17_transfer(&params));

    // The same reader failure for an uninvolved hash keeps the transfer
    // eligible, so the refusal above is the recipient read.
    let mut failing_elsewhere =
        engine_with_scripted_lookup(&script, from, uninvolved, ScriptedLookupOutcome::ReadError);
    assert!(failing_elsewhere.can_execute_direct_nep17_transfer(&params));
}

#[test]
fn instruction_limit_is_respected_in_direct_dispatch() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[16; 20]).unwrap();
    let to = UInt160::from_bytes(&[17; 20]).unwrap();
    let script = transfer_script(gas.hash(), from, to, 100);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();
    // Entry instructions plus the native PUSH0; CallNative; RET method entry.
    let required = params.entry_instructions.len() as u64 + 3;

    let snapshot = funded_snapshot(&gas, from, 10_000);
    let mut exact = engine_with_instruction_limit(&script, from, Arc::clone(&snapshot), required);
    assert!(exact.can_execute_direct_nep17_transfer(&params));
    assert_eq!(exact.execute_direct_nep17_transfer(&params), VmState::HALT);
    assert_eq!(exact.instructions_executed(), required);
    assert_eq!(
        gas.balance_of_snapshot(snapshot.as_ref(), &to)
            .expect("to balance"),
        BigInt::from(100)
    );

    let snapshot = funded_snapshot(&gas, from, 10_000);
    let mut starved = engine_with_instruction_limit(&script, from, snapshot, required - 1);
    assert!(!starved.can_execute_direct_nep17_transfer(&params));
    // The canonical interpreter owns the shortfall and faults as it always does.
    assert_eq!(starved.execute_allow_fault(), VmState::FAULT);
    assert!(
        starved
            .fault_exception()
            .is_some_and(|message| message.contains("Instruction limit exceeded"))
    );
}

/// Computes the standby BFT address that `NeoToken::initialize` funds with the
/// whole genesis supply, mirroring the mainnet bootstrap mint.
fn bft_account() -> UInt160 {
    NativeHelpers::get_bft_address(&genesis_settings().standby_validators())
}

fn neo_funded_snapshot() -> Arc<PersistenceDataCache> {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    seed_native_contract_states(snapshot.as_ref(), &genesis_settings());
    let mut engine = make_engine_with_settings(None, Arc::clone(&snapshot), genesis_settings());
    NeoToken::new()
        .initialize(&mut engine)
        .expect("seed genesis NEO onto the standby BFT account");
    snapshot
}

#[test]
fn successful_neo_transfer_has_exact_receipt_and_storage_parity() {
    let neo = NeoToken::new();
    let from = bft_account();
    let to = UInt160::from_bytes(&[18; 20]).unwrap();
    let script = transfer_script(neo.hash(), from, to, 100);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();
    let snapshot = neo_funded_snapshot();
    let (canonical, _) = assert_direct_matches_canonical(
        &params,
        &script,
        transaction(&script, from),
        Arc::clone(&snapshot),
    );
    assert_eq!(canonical.state, VmState::HALT);
    assert!(canonical.notifications.contains("Transfer"));
    // The differential executions forked the snapshot, so the base snapshot
    // must still hold the untouched genesis balances.
    assert_eq!(
        neo.balance_of_snapshot(snapshot.as_ref(), &from)
            .expect("sender NEO balance"),
        BigInt::from(100_000_000)
    );
    assert_eq!(
        neo.balance_of_snapshot(snapshot.as_ref(), &to)
            .expect("recipient NEO balance"),
        BigInt::from(0)
    );
}

#[test]
fn zero_and_self_neo_transfers_match_canonical() {
    let neo = NeoToken::new();
    let from = bft_account();
    let to = UInt160::from_bytes(&[19; 20]).unwrap();
    for (recipient, amount) in [(to, 0), (from, 25)] {
        let script = transfer_script(neo.hash(), from, recipient, amount);
        let params = Nep17Parser::parse_transfer_script(&script).unwrap();
        let snapshot = neo_funded_snapshot();
        let (canonical, _) =
            assert_direct_matches_canonical(&params, &script, transaction(&script, from), snapshot);
        assert_eq!(canonical.state, VmState::HALT);
    }
}

/// Runs the stored script against an isolated fork of the base snapshot,
/// standing in for the ledger's `VerificationContext`.
struct ForkedCanonicalSource {
    snapshot: Arc<PersistenceDataCache>,
    script: Vec<u8>,
    witness: UInt160,
}

impl CanonicalVerificationSource for ForkedCanonicalSource {
    fn execute_canonical(&self, _script: &[u8]) -> Result<ApplicationEngine, String> {
        // The fork must keep the transaction context: the native transfer
        // verifies the sender witness, and a containerless fork would fault
        // the canonical side before any parity comparison could run.
        let mut engine = make_engine(
            Some(transaction(&self.script, self.witness)),
            Arc::new(self.snapshot.fork_isolated()),
        );
        engine
            .load_script(self.script.clone(), CallFlags::ALL, None)
            .map_err(|error| error.to_string())?;
        engine.execute_allow_fault();
        Ok(engine)
    }
}

fn verify_request<'a>(
    params: &'a TransferParams,
    script: &'a [u8],
    source: Option<&'a ForkedCanonicalSource>,
) -> ExecutionRequest<'a> {
    ExecutionRequest::new(ExecutionMode::Verify)
        .with_transfer(Some(params))
        .with_script(Some(script))
        .with_canonical_source(source.map(|value| value as &dyn CanonicalVerificationSource))
}

fn engine_ready_for_verify(
    script: &[u8],
    witness: UInt160,
    snapshot: Arc<PersistenceDataCache>,
) -> ApplicationEngine {
    let mut engine = make_engine(Some(transaction(script, witness)), snapshot);
    engine
        .load_script(script.to_vec(), CallFlags::ALL, None)
        .unwrap();
    engine
}

#[test]
fn verify_mode_confirms_parity_when_both_sides_agree() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[20; 20]).unwrap();
    let to = UInt160::from_bytes(&[21; 20]).unwrap();
    let script = transfer_script(gas.hash(), from, to, 1000);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();
    let snapshot = funded_snapshot(&gas, from, 10_000);
    let source = ForkedCanonicalSource {
        snapshot: Arc::clone(&snapshot),
        script: script.clone(),
        witness: from,
    };
    let mut engine = engine_ready_for_verify(&script, from, snapshot);
    let report = execute_application_script(
        &mut engine,
        &verify_request(&params, &script, Some(&source)),
    );
    assert_eq!(report.state, VmState::HALT);
    assert_eq!(report.state, engine.state());
    assert_eq!(report.strategy, ExecutionStrategy::DirectTransfer);
    assert_eq!(report.verification_error, None);
}

#[test]
fn verify_mode_surfaces_divergence_between_strategies() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[22; 20]).unwrap();
    let to = UInt160::from_bytes(&[23; 20]).unwrap();
    let script = transfer_script(gas.hash(), from, to, 1000);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();
    let snapshot = funded_snapshot(&gas, from, 10_000);
    // The isolated canonical run transfers one datooshi more, so its
    // fingerprint can never match the direct receipt.
    let divergent = transfer_script(gas.hash(), from, to, 1001);
    let source = ForkedCanonicalSource {
        snapshot: Arc::clone(&snapshot),
        script: divergent,
        witness: from,
    };
    let mut engine = engine_ready_for_verify(&script, from, snapshot);
    let report = execute_application_script(
        &mut engine,
        &verify_request(&params, &script, Some(&source)),
    );
    // The direct receipt is kept verbatim; the mismatch is reported, not retried.
    assert_eq!(report.strategy, ExecutionStrategy::DirectTransfer);
    assert_eq!(report.state, VmState::HALT);
    assert_eq!(report.state, engine.state());
    let message = report
        .verification_error
        .expect("divergence must be reported");
    assert!(message.contains("divergence"));
    assert_eq!(engine.fault_exception(), None);
}

#[test]
fn verify_mode_falls_back_without_isolated_context() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[24; 20]).unwrap();
    let to = UInt160::from_bytes(&[25; 20]).unwrap();
    let script = transfer_script(gas.hash(), from, to, 1000);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();
    let snapshot = funded_snapshot(&gas, from, 10_000);
    let mut engine = engine_ready_for_verify(&script, from, snapshot);
    let report = execute_application_script(&mut engine, &verify_request(&params, &script, None));
    assert_eq!(report.strategy, ExecutionStrategy::Canonical);
    assert_eq!(report.state, VmState::HALT);
    assert_eq!(
        report.verification_error.as_deref(),
        Some("missing isolated verification context")
    );
}

#[test]
fn direct_transfer_requires_allow_call_and_uses_persisting_height_hardforks() {
    use neo_execution::PolicyContract;
    use neo_execution::application_engine::DirectTransferDeclineReason;
    use neo_protocol::Hardfork;
    use neo_storage::{StorageItem, StorageKey};

    let gas = GasToken::new();
    let neo = NeoToken::new();
    let from = UInt160::from_bytes(&[26; 20]).unwrap();
    let to = UInt160::from_bytes(&[27; 20]).unwrap();
    let script = transfer_script(gas.hash(), from, to, 1000);
    let params = Nep17Parser::parse_transfer_script(&script).unwrap();

    // 1. Direct dispatch must respect current frame CallFlags (READ_STATES | ALLOW_CALL).
    for restricted_flags in [
        CallFlags::STATES | CallFlags::READ_STATES,
        CallFlags::ALLOW_CALL,
        CallFlags::NONE,
    ] {
        let snapshot = funded_snapshot(&gas, from, 10_000);
        let mut canonical = make_engine(Some(transaction(&script, from)), Arc::clone(&snapshot));
        canonical
            .load_script(script.clone(), restricted_flags, None)
            .unwrap();
        let canonical_state = canonical.execute_allow_fault();

        let mut direct = make_engine(Some(transaction(&script, from)), snapshot);
        direct
            .load_script(script.clone(), restricted_flags, None)
            .unwrap();
        assert_eq!(
            direct.direct_transfer_decline_reason(&params),
            Some(DirectTransferDeclineReason::EngineState)
        );
        let report = execute_application_script(
            &mut direct,
            &ExecutionRequest::new(ExecutionMode::Auto)
                .with_transfer(Some(&params))
                .with_script(Some(&script)),
        );
        assert_eq!(report.strategy, ExecutionStrategy::Canonical);
        assert_eq!(report.state, VmState::FAULT);
        assert_eq!(direct.state(), canonical_state);
    }

    // 2. Hardfork checks must use persisting_index() rather than Ledger current_block_index().
    let neo_from = bft_account();
    let neo_script = transfer_script(neo.hash(), neo_from, to, 1);
    let neo_params = Nep17Parser::parse_transfer_script(&neo_script).unwrap();
    let snapshot = neo_funded_snapshot();
    snapshot.add(
        StorageKey::create_with_uint160(PolicyContract::new().id(), 15, &to),
        StorageItem::from_bytes(vec![]),
    );

    let mut settings = genesis_settings();
    settings.hardforks.insert(Hardfork::HfHuyao, 1);
    let block_height_1 = Block::from_parts(
        Header::from_parts(
            0,
            Default::default(),
            Default::default(),
            1_468_595_301_000,
            0,
            1,
            0,
            UInt160::zero(),
            Witness::empty(),
            None,
        ),
        vec![],
    );
    let mut engine = ApplicationEngine::new_with_shared_block(
        TriggerType::Application,
        Some(transaction(&neo_script, neo_from)),
        Arc::clone(&snapshot),
        Some(Arc::new(block_height_1)),
        settings,
        TEST_MODE_GAS,
        None,
        neo_execution::composition::default_native_services(),
    )
    .expect("application engine");
    engine
        .load_script(neo_script.clone(), CallFlags::ALL, None)
        .unwrap();
    assert_eq!(
        engine.direct_transfer_decline_reason(&neo_params),
        Some(DirectTransferDeclineReason::ParticipantKind)
    );
}

#[test]
fn deferred_verify_mode_matches_canonical_across_halt_fault_and_fallbacks() {
    use neo_execution::application_engine::DirectTransferDeclineReason;
    use neo_primitives::{WitnessCondition, WitnessRule, WitnessRuleAction};

    let gas = GasToken::new();
    let neo = NeoToken::new();
    let from = UInt160::from_bytes(&[30; 20]).unwrap();
    let to = UInt160::from_bytes(&[31; 20]).unwrap();

    // 1. Deferred GAS transfer HALT parity.
    let gas_script = transfer_script(gas.hash(), from, to, 1_234);
    let gas_params = Nep17Parser::parse_transfer_script(&gas_script).unwrap();
    let snapshot = funded_snapshot(&gas, from, 10_000);
    let source = ForkedCanonicalSource {
        snapshot: Arc::clone(&snapshot),
        script: gas_script.clone(),
        witness: from,
    };
    let mut deferred_gas = make_engine(Some(transaction(&gas_script, from)), snapshot);
    let report = execute_application_script(
        &mut deferred_gas,
        &ExecutionRequest::new(ExecutionMode::Verify)
            .with_transfer(Some(&gas_params))
            .with_deferred_script(Some(&gas_script))
            .with_canonical_source(Some(&source)),
    );
    assert_eq!(report.state, VmState::HALT);
    assert_eq!(report.strategy, ExecutionStrategy::DirectTransfer);
    assert_eq!(report.verification_error, None);

    // 2. Deferred NEO transfer HALT parity.
    let neo_from = bft_account();
    let neo_script = transfer_script(neo.hash(), neo_from, to, 5);
    let neo_params = Nep17Parser::parse_transfer_script(&neo_script).unwrap();
    let neo_snapshot = neo_funded_snapshot();
    let neo_source = ForkedCanonicalSource {
        snapshot: Arc::clone(&neo_snapshot),
        script: neo_script.clone(),
        witness: neo_from,
    };
    let mut deferred_neo = make_engine(Some(transaction(&neo_script, neo_from)), neo_snapshot);
    let neo_report = execute_application_script(
        &mut deferred_neo,
        &ExecutionRequest::new(ExecutionMode::Verify)
            .with_transfer(Some(&neo_params))
            .with_deferred_script(Some(&neo_script))
            .with_canonical_source(Some(&neo_source)),
    );
    assert_eq!(neo_report.state, VmState::HALT);
    assert_eq!(neo_report.strategy, ExecutionStrategy::DirectTransfer);
    assert_eq!(neo_report.verification_error, None);

    // 3. Deferred ASSERT failure produces identical fault exception & clean storage.
    let fail_script = transfer_script(gas.hash(), from, to, 99_999);
    let fail_params = Nep17Parser::parse_transfer_script(&fail_script).unwrap();
    let fail_snapshot = funded_snapshot(&gas, from, 100);
    let fail_source = ForkedCanonicalSource {
        snapshot: Arc::clone(&fail_snapshot),
        script: fail_script.clone(),
        witness: from,
    };
    let mut deferred_fail = make_engine(Some(transaction(&fail_script, from)), fail_snapshot);
    let fail_report = execute_application_script(
        &mut deferred_fail,
        &ExecutionRequest::new(ExecutionMode::Verify)
            .with_transfer(Some(&fail_params))
            .with_deferred_script(Some(&fail_script))
            .with_canonical_source(Some(&fail_source)),
    );
    assert_eq!(fail_report.state, VmState::FAULT);
    assert_eq!(fail_report.strategy, ExecutionStrategy::DirectTransfer);
    assert_eq!(fail_report.verification_error, None);
    assert!(deferred_fail.fault_exception().is_some());

    // 4. WITNESS_RULES signer declines cleanly and falls back to canonical.
    let mut rules_tx = Transaction::new();
    rules_tx.set_script(gas_script.clone());
    let mut rule_signer = Signer::new(from, WitnessScope::WITNESS_RULES);
    rule_signer.rules = vec![WitnessRule::new(
        WitnessRuleAction::Allow,
        WitnessCondition::CalledByEntry,
    )];
    rules_tx.set_signers(vec![rule_signer]);
    let mut rules_engine = make_engine(
        Some(Arc::new(rules_tx)),
        funded_snapshot(&gas, from, 10_000),
    );
    assert_eq!(
        rules_engine.direct_transfer_decline_reason_deferred(&gas_params),
        Some(DirectTransferDeclineReason::EngineState)
    );
    let rules_report = execute_application_script(
        &mut rules_engine,
        &ExecutionRequest::new(ExecutionMode::Auto)
            .with_transfer(Some(&gas_params))
            .with_deferred_script(Some(&gas_script)),
    );
    assert_eq!(rules_report.strategy, ExecutionStrategy::Canonical);
    assert_eq!(rules_report.state, VmState::HALT);

    // 5. Low remaining gas (pre-SYSCALL OOG) declines cleanly and runs canonical fallback.
    let mut oog_engine = ApplicationEngine::new_with_shared_block(
        TriggerType::Application,
        Some(transaction(&gas_script, from)),
        funded_snapshot(&gas, from, 10_000),
        Some(Arc::new(block())),
        ProtocolSettings::default(),
        100,
        None,
        neo_execution::composition::default_native_services(),
    )
    .expect("oog engine");
    assert_eq!(
        oog_engine.direct_transfer_decline_reason_deferred(&gas_params),
        Some(DirectTransferDeclineReason::EngineState)
    );
    let oog_report = execute_application_script(
        &mut oog_engine,
        &ExecutionRequest::new(ExecutionMode::Auto)
            .with_transfer(Some(&gas_params))
            .with_deferred_script(Some(&gas_script)),
    );
    assert_eq!(oog_report.strategy, ExecutionStrategy::Canonical);
    assert_eq!(oog_report.state, VmState::FAULT);
}

fn hardfork_settings(include_huyao: bool) -> ProtocolSettings {
    let mut settings = ProtocolSettings::default();
    let forks = [
        Hardfork::HfAspidochelone,
        Hardfork::HfBasilisk,
        Hardfork::HfCockatrice,
        Hardfork::HfDomovoi,
        Hardfork::HfEchidna,
        Hardfork::HfFaun,
        Hardfork::HfGorgon,
    ];
    for fork in forks {
        settings.hardforks.insert(fork, 0);
    }
    if include_huyao {
        settings.hardforks.insert(Hardfork::HfHuyao, 0);
    }
    settings
}

struct SettingsForkedCanonicalSource {
    snapshot: Arc<PersistenceDataCache>,
    script: Vec<u8>,
    tx: Arc<dyn Verifiable>,
    settings: ProtocolSettings,
    gas_limit: i64,
}

impl CanonicalVerificationSource for SettingsForkedCanonicalSource {
    fn execute_canonical(&self, _script: &[u8]) -> Result<ApplicationEngine, String> {
        let mut engine = ApplicationEngine::new_with_shared_block(
            TriggerType::Application,
            Some(Arc::clone(&self.tx)),
            Arc::new(self.snapshot.fork_isolated()),
            Some(Arc::new(block())),
            self.settings.clone(),
            self.gas_limit,
            None,
            neo_execution::composition::default_native_services(),
        )
        .map_err(|error| error.to_string())?;
        engine
            .load_script(self.script.clone(), CallFlags::ALL, None)
            .map_err(|error| error.to_string())?;
        engine.execute_allow_fault();
        Ok(engine)
    }
}

fn make_settings_engine(
    tx: Arc<dyn Verifiable>,
    snapshot: Arc<PersistenceDataCache>,
    settings: ProtocolSettings,
    gas_limit: i64,
) -> ApplicationEngine {
    ApplicationEngine::new_with_shared_block(
        TriggerType::Application,
        Some(tx),
        snapshot,
        Some(Arc::new(block())),
        settings,
        gas_limit,
        None,
        neo_execution::composition::default_native_services(),
    )
    .expect("application engine")
}

#[test]
fn zero_vm_gas_transfer_and_trivial_ret_match_canonical_across_gorgon_and_huyao() {
    let gas = GasToken::new();
    let from = UInt160::from_bytes(&[30; 20]).unwrap();
    let to = UInt160::from_bytes(&[31; 20]).unwrap();
    let unknown = UInt160::from_bytes(&[32; 20]).unwrap();

    for include_huyao in [false, true] {
        let settings = hardfork_settings(include_huyao);

        // 1. Normal transfer, 0-amount, self-transfer, and full balance drain (key delete).
        for (recipient, initial, amount) in [
            (to, 10_000i64, 1_234i64),
            (to, 10_000, 0),
            (from, 10_000, 500),
            (to, 5_000, 5_000),
        ] {
            let script = transfer_script(gas.hash(), from, recipient, amount);
            let params = Nep17Parser::parse_transfer_script(&script).unwrap();
            let tx = transaction(&script, from);
            let snapshot = funded_snapshot(&gas, from, initial);
            let source = SettingsForkedCanonicalSource {
                snapshot: Arc::clone(&snapshot),
                script: script.clone(),
                tx: Arc::clone(&tx),
                settings: settings.clone(),
                gas_limit: TEST_MODE_GAS,
            };
            let mut engine = make_settings_engine(tx, snapshot, settings.clone(), TEST_MODE_GAS);
            let report = execute_application_script(
                &mut engine,
                &ExecutionRequest::new(ExecutionMode::Verify)
                    .with_transfer(Some(&params))
                    .with_deferred_script(Some(&script))
                    .with_canonical_source(Some(&source)),
            );
            assert_eq!(report.state, VmState::HALT, "huyao={include_huyao}");
            assert_eq!(report.strategy, ExecutionStrategy::DirectTransfer);
            assert_eq!(
                report.verification_error, None,
                "verify mismatch for huyao={include_huyao} recipient={recipient} amount={amount}"
            );
        }

        // 2. CUSTOM_CONTRACTS signer scope allowing GasToken.
        {
            let script = transfer_script(gas.hash(), from, to, 250);
            let params = Nep17Parser::parse_transfer_script(&script).unwrap();
            let mut signer = Signer::new(from, WitnessScope::CUSTOM_CONTRACTS);
            signer.allowed_contracts = vec![gas.hash()];
            let mut custom_tx = Transaction::new();
            custom_tx.set_script(script.clone());
            custom_tx.set_signers(vec![signer]);
            let tx: Arc<dyn Verifiable> = Arc::new(custom_tx);
            let snapshot = funded_snapshot(&gas, from, 5_000);
            let source = SettingsForkedCanonicalSource {
                snapshot: Arc::clone(&snapshot),
                script: script.clone(),
                tx: Arc::clone(&tx),
                settings: settings.clone(),
                gas_limit: TEST_MODE_GAS,
            };
            let mut engine = make_settings_engine(tx, snapshot, settings.clone(), TEST_MODE_GAS);
            let report = execute_application_script(
                &mut engine,
                &ExecutionRequest::new(ExecutionMode::Verify)
                    .with_transfer(Some(&params))
                    .with_deferred_script(Some(&script))
                    .with_canonical_source(Some(&source)),
            );
            assert_eq!(report.state, VmState::HALT);
            assert_eq!(report.verification_error, None);
        }

        // 3. Insufficient balance fault, unauthorized witness fault, and tight gas limit.
        for (witness, initial, amount, gas_limit) in [
            (from, 100i64, 9_999i64, TEST_MODE_GAS),
            (unknown, 10_000, 100, TEST_MODE_GAS),
            (from, 10_000, 100, 2_000_000),
        ] {
            let script = transfer_script(gas.hash(), from, to, amount);
            let params = Nep17Parser::parse_transfer_script(&script).unwrap();
            let tx = transaction(&script, witness);
            let snapshot = funded_snapshot(&gas, from, initial);
            let source = SettingsForkedCanonicalSource {
                snapshot: Arc::clone(&snapshot),
                script: script.clone(),
                tx: Arc::clone(&tx),
                settings: settings.clone(),
                gas_limit,
            };
            let mut engine = make_settings_engine(tx, snapshot, settings.clone(), gas_limit);
            let report = execute_application_script(
                &mut engine,
                &ExecutionRequest::new(ExecutionMode::Verify)
                    .with_transfer(Some(&params))
                    .with_deferred_script(Some(&script))
                    .with_canonical_source(Some(&source)),
            );
            assert_eq!(report.state, VmState::FAULT);
            assert_eq!(report.verification_error, None);
        }

        // 4. Trivial empty, RET, and NOP*+RET scripts (including tight gas limit fallback).
        for (script, gas_limit, expected_state, expected_strategy) in [
            (
                vec![],
                TEST_MODE_GAS,
                VmState::HALT,
                ExecutionStrategy::DirectTransfer,
            ),
            (
                vec![OpCode::RET.byte()],
                TEST_MODE_GAS,
                VmState::HALT,
                ExecutionStrategy::DirectTransfer,
            ),
            (
                vec![OpCode::NOP.byte(), OpCode::NOP.byte(), OpCode::RET.byte()],
                TEST_MODE_GAS,
                VmState::HALT,
                ExecutionStrategy::DirectTransfer,
            ),
            (
                vec![OpCode::NOP.byte(); 5]
                    .into_iter()
                    .chain(std::iter::once(OpCode::RET.byte()))
                    .collect(),
                1,
                VmState::FAULT,
                ExecutionStrategy::Canonical,
            ),
        ] {
            let trivial = parse_trivial_ret_script(&script).expect("trivial script");
            let tx = transaction(&script, from);
            let snapshot = Arc::new(PersistenceDataCache::new(false));
            let source = SettingsForkedCanonicalSource {
                snapshot: Arc::clone(&snapshot),
                script: script.clone(),
                tx: Arc::clone(&tx),
                settings: settings.clone(),
                gas_limit,
            };
            let mut engine = make_settings_engine(tx, snapshot, settings.clone(), gas_limit);
            let report = execute_application_script(
                &mut engine,
                &ExecutionRequest::new(ExecutionMode::Verify)
                    .with_trivial_ret(Some(trivial))
                    .with_deferred_script(Some(&script))
                    .with_canonical_source(Some(&source)),
            );
            assert_eq!(report.state, expected_state);
            assert_eq!(report.strategy, expected_strategy);
            assert_eq!(report.verification_error, None);
        }
    }
}
