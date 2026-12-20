#![allow(dead_code, unused_imports)]

use super::*;
use crate::error::CoreResult;
use neo_protocol::signer::Signer;
use neo_vm::{RwKey, RwSetTracker, ScriptBuilder, VmState};

mod part_1;
mod part_2;
mod part_3;

// Engine-owned no-op native service doubles. The engine layer must not
// depend on concrete natives, so these tests inject minimal trait objects
// rather than the composition crate's real reader. The two tests below
// execute storage syscalls against a contract injected via
// `put_contract_cache` and never trigger a native/contract read, so the
// empty implementations are sufficient and introduce no reverse edge.
pub(super) struct NoopStateReader;

impl NativeStateReader for NoopStateReader {
    fn contract(
        &self,
        _snapshot: &PersistenceDataCache,
        _hash: &UInt160,
    ) -> CoreResult<Option<ContractState>> {
        Ok(None)
    }
    fn current_index(&self, _snapshot: &PersistenceDataCache) -> CoreResult<u32> {
        Ok(0)
    }
    fn is_blocked(&self, _snapshot: &PersistenceDataCache, _hash: &UInt160) -> CoreResult<bool> {
        Ok(false)
    }
    fn whitelisted_fee(
        &self,
        _snapshot: &PersistenceDataCache,
        _hash: &UInt160,
        _method: &str,
        _param_count: u32,
    ) -> CoreResult<Option<i64>> {
        Ok(None)
    }
    fn oracle_original_signers(
        &self,
        _snapshot: &PersistenceDataCache,
        _id: u64,
    ) -> CoreResult<Option<Vec<Signer>>> {
        Ok(None)
    }
}

pub(super) struct NoopResolver;

impl WitnessHashResolver for NoopResolver {
    fn resolve(
        &self,
        _verifiable: &dyn neo_primitives::Verifiable,
        _snapshot: &PersistenceDataCache,
    ) -> Vec<UInt160> {
        Vec::new()
    }
}

pub(super) fn test_services() -> EngineNativeServices {
    EngineNativeServices {
        registry: NativeRegistry::empty(),
        state_reader: Arc::new(NoopStateReader),
        witness_hash_resolver: Arc::new(NoopResolver),
        policy_hash: UInt160::zero(),
        default_exec_fee_factor: 30,
        default_storage_price: 100_000,
    }
}

pub(super) fn contract_engine(
    snapshot: Arc<PersistenceDataCache>,
    script: Vec<u8>,
) -> (ApplicationEngine, UInt160) {
    contract_engine_with_container(snapshot, script, None)
}

pub(super) fn contract_engine_with_container(
    snapshot: Arc<PersistenceDataCache>,
    script: Vec<u8>,
    container: Option<Arc<dyn Verifiable>>,
) -> (ApplicationEngine, UInt160) {
    let hash = UInt160::from_bytes(&[0x42; 20]).expect("contract hash");
    let contract = ContractState {
        id: 42,
        hash,
        ..Default::default()
    };
    // `ProtocolSettings::default()` normalizes Huyao (the last
    // configuration-managed hardfork) to genesis, which routes Faun through
    // the policy table; the Noop state reader has no such table, so keep
    // Huyao ahead of this block and enable Faun from the configuration
    // (see policy_contract tests for the same pattern).
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfFaun, 0);
    settings.hardforks.insert(Hardfork::HfHuyao, 1_000_000);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        container,
        snapshot,
        None,
        settings,
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("application engine");
    assert!(engine.is_hardfork_enabled(Hardfork::HfFaun));
    engine.put_contract_cache(hash, contract);
    engine
        .load_script(script, CallFlags::ALL, Some(hash))
        .expect("load contract script");
    (engine, hash)
}

// ---- System.Storage.FindWithStart (HF_Huyao) ---------------------------

/// `contract_engine_with_container` with `HF_Huyao` active at height 1: over
/// the empty snapshot the persisting index is 1, so the hardfork resolves
/// through ProtocolSettings without consulting the (empty) on-chain Policy
/// table (see the std_lib strLen tests for the same trick).
pub(super) fn huyao_contract_engine(
    snapshot: Arc<PersistenceDataCache>,
    script: Vec<u8>,
) -> (ApplicationEngine, UInt160) {
    let hash = UInt160::from_bytes(&[0x42; 20]).expect("contract hash");
    let contract = ContractState {
        id: 42,
        hash,
        ..Default::default()
    };
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfFaun, 0);
    settings.hardforks.insert(Hardfork::HfHuyao, 1);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        settings,
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("application engine");
    assert!(engine.is_hardfork_enabled(Hardfork::HfHuyao));
    engine.put_contract_cache(hash, contract);
    engine
        .load_script(script, CallFlags::ALL, Some(hash))
        .expect("load contract script");
    (engine, hash)
}

/// Seeds contract 42 storage with suffixes spanning both sides of the
/// search starts used by the tests below.
pub(super) fn seed_find_entries(snapshot: &PersistenceDataCache) {
    for (suffix, value) in [
        ("ab0", "zero"),
        ("ab1", "one"),
        ("ab2", "two"),
        ("ac1", "other"),
        ("b1", "unrelated"),
    ] {
        snapshot.add(
            StorageKey::new(42, suffix.as_bytes().to_vec()),
            StorageItem::from_bytes(value.as_bytes().to_vec()),
        );
    }
}

/// Emits one iterator round: `DUP Next DROP DUP Value`, leaving the entry
/// pushed above the iterator.
pub(super) fn emit_next_value(script: &mut ScriptBuilder) {
    script.emit_opcode(OpCode::DUP);
    script
        .emit_syscall("System.Iterator.Next")
        .expect("Iterator.Next syscall");
    script.emit_opcode(OpCode::DROP);
    script.emit_opcode(OpCode::DUP);
    script
        .emit_syscall("System.Iterator.Value")
        .expect("Iterator.Value syscall");
}

// ---- storage contexts are issued, never assembled ----------------------

/// Emits `System.Storage.GetContext`: a script has no way to write a context
/// of its own into the evaluation stack.
pub(super) fn emit_get_context(script: &mut ScriptBuilder) {
    script
        .emit_syscall("System.Storage.GetContext")
        .expect("GetContext syscall");
}

/// The four bytes of a contract id and a read-write flag: what a context
/// looked like on the stack before it became an interop object.
pub(super) fn forged_context(contract_id: i32) -> Vec<u8> {
    let mut bytes = contract_id.to_le_bytes().to_vec();
    bytes.push(0);
    bytes
}

// ---- multisig accounts ---------------------------------------------------

/// A script calling `System.Contract.CreateMultisigAccount(m, keys)` that
/// leaves the account on the stack.
pub(super) fn multisig_account_script(m: i64, keys: &[Vec<u8>]) -> Vec<u8> {
    let mut script = ScriptBuilder::new();
    for key in keys {
        script.emit_push(key);
    }
    script.emit_push_int(keys.len() as i64);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(m);
    script
        .emit_syscall("System.Contract.CreateMultisigAccount")
        .expect("CreateMultisigAccount syscall");
    script.emit_opcode(OpCode::RET);
    script.to_array()
}

/// The secp256r1 points `n * G` for small `n`.
pub(super) fn point(n: u8) -> neo_cryptography::ECPoint {
    let mut private = [0u8; 32];
    private[31] = n;
    let public = neo_cryptography::signature::Secp256r1Crypto::derive_public_key(&private)
        .expect("secp256r1 public key");
    neo_cryptography::ECPoint::from_bytes(&public).expect("secp256r1 point")
}

// ---- read-write set instrumentation -----------------------------------

pub(super) const CONTRACT_ID: i32 = 42;

/// The read-write set key of a contract storage entry.
pub(super) fn rw_key(contract_id: i32, suffix: &[u8]) -> RwKey {
    RwKey::new(StorageKey::new(contract_id, suffix.to_vec()).to_array())
}

/// Reads `read_key` (which is absent) and writes `write_key`.
pub(super) fn read_then_write_script(read_key: &[u8], write_key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut script = ScriptBuilder::new();
    // System.Storage.Get(context, key) pops the context first, then the key.
    script.emit_push(read_key);
    emit_get_context(&mut script);
    script
        .emit_syscall("System.Storage.Get")
        .expect("Get syscall");
    script.emit_opcode(OpCode::DROP);
    // System.Storage.Put(context, key, value) pops value last.
    script.emit_push(value);
    script.emit_push(write_key);
    emit_get_context(&mut script);
    script
        .emit_syscall("System.Storage.Put")
        .expect("Put syscall");
    script.emit_opcode(OpCode::RET);
    script.to_array()
}

/// Builds an engine for `script` with read-write set recording enabled.
pub(super) fn tracked_engine(
    snapshot: &Arc<PersistenceDataCache>,
    script: Vec<u8>,
) -> ApplicationEngine {
    tracked_engine_with_container(snapshot, script, None)
}

pub(super) fn tracked_engine_with_container(
    snapshot: &Arc<PersistenceDataCache>,
    script: Vec<u8>,
    container: Option<Arc<dyn Verifiable>>,
) -> ApplicationEngine {
    let (mut engine, _) = contract_engine_with_container(Arc::clone(snapshot), script, container);
    engine.enable_rw_set_tracking();
    assert!(engine.is_rw_set_tracking_enabled());
    engine
}

pub(super) fn run_script(snapshot: &Arc<PersistenceDataCache>, script: Vec<u8>) -> RwSetTracker {
    let mut engine = tracked_engine(snapshot, script);
    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    engine.take_rw_set().expect("recorded read-write set")
}

pub(super) fn test_contract_with_event(
    contract_hash: UInt160,
    event_name: &str,
    param_type: ContractParameterType,
) -> ContractState {
    use crate::manifest::{ContractEventDescriptor, ContractParameterDefinition};
    let mut contract = ContractState {
        id: 1,
        hash: contract_hash,
        ..Default::default()
    };
    contract.manifest.abi.events.push(ContractEventDescriptor {
        name: event_name.to_string(),
        parameters: vec![ContractParameterDefinition {
            name: "arg".to_string(),
            param_type,
        }],
    });
    contract
}

#[test]
fn reset_for_next_tx_evicts_pre_huyao_per_context_parsed_scripts() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let (mut engine, contract_hash) = contract_engine_with_container(snapshot, vec![0x40], None);
    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    let contract_state = Arc::new(test_contract_with_event(
        contract_hash,
        "Transfer",
        ContractParameterType::Any,
    ));
    let mut seeded = std::collections::HashMap::new();
    seeded.insert(contract_hash, Arc::clone(&contract_state));

    let parsed = Arc::new(neo_vm::Script::new_relaxed(vec![0x40]));
    engine.parsed_contract_scripts.insert(
        (contract_hash, 0),
        (Arc::downgrade(&contract_state), Arc::clone(&parsed)),
    );
    engine.parsed_contract_scripts.insert(
        (contract_hash, 101),
        (Arc::downgrade(&contract_state), Arc::clone(&parsed)),
    );
    engine.parsed_contract_scripts.insert(
        (contract_hash, 102),
        (Arc::downgrade(&contract_state), parsed),
    );

    let seeded: crate::application_engine::SharedContractMap = Arc::new(
        seeded
            .into_iter()
            .collect::<rustc_hash::FxHashMap<_, _>>(),
    );
    assert!(engine.try_reset_for_next_transaction_in_block(None, 10_0000_0000, &seeded));
    assert_eq!(
        engine.parsed_contract_scripts.len(),
        1,
        "stale pre-Huyao per-context entries must be evicted on engine reset"
    );
    assert!(
        engine
            .parsed_contract_scripts
            .contains_key(&(contract_hash, 0))
    );
}
