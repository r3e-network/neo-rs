//! Regression tests for cross-contract dynamic self-calls (`System.Contract.Call`
//! to the currently executing contract hash, which reuses cached `Arc<Script>`).

use std::sync::Arc;

use neo_primitives::{CallFlags, TriggerType, UInt160, Verifiable, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Transaction;
use neo_protocol::signer::Signer;
use neo_smart_contract::application_engine::{
    ApplicationEngine, EngineNativeServices, NativeRegistry, NativeStateReader, TEST_MODE_GAS,
    WitnessHashResolver,
};
use neo_smart_contract::contract_state::NefFile;
use neo_smart_contract::manifest::ContractManifest;
use neo_smart_contract::{ContractState, CoreResult};
use neo_storage::StorageKey;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{OpCode, ScriptBuilder, StackItem, VmState};

const CONTRACT_ID: i32 = 42;

struct SelfContractStateReader {
    contract: ContractState,
}

impl NativeStateReader for SelfContractStateReader {
    fn contract(
        &self,
        _snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> CoreResult<Option<ContractState>> {
        if *hash == self.contract.hash {
            Ok(Some(self.contract.clone()))
        } else {
            Ok(None)
        }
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

struct NoopResolver;

impl WitnessHashResolver for NoopResolver {
    fn resolve(
        &self,
        _verifiable: &dyn Verifiable,
        _snapshot: &PersistenceDataCache,
    ) -> Vec<UInt160> {
        Vec::new()
    }
}

struct MethodSpec {
    name: &'static str,
    offset: usize,
    return_type: &'static str,
    safe: bool,
}

fn build_contract_and_engine(
    snapshot: Arc<PersistenceDataCache>,
    script_bytes: Vec<u8>,
    methods: &[MethodSpec],
    entry_method: &str,
) -> (ApplicationEngine, UInt160) {
    let contract_hash = UInt160::from_bytes(&[0x42u8; 20]).expect("contract hash");
    let abi_methods: Vec<serde_json::Value> = methods
        .iter()
        .map(|m| {
            serde_json::json!({
                "name": m.name,
                "parameters": [],
                "returntype": m.return_type,
                "offset": m.offset,
                "safe": m.safe
            })
        })
        .collect();
    let manifest_json = serde_json::json!({
        "name": "SelfCaller",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": abi_methods,
            "events": []
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": "*",
        "extra": null
    });
    let manifest = ContractManifest::parse_bytes(manifest_json.to_string().as_bytes())
        .expect("valid manifest");
    let contract = ContractState::new(
        CONTRACT_ID,
        contract_hash,
        NefFile::new("test".to_string(), script_bytes),
        manifest,
    );
    let services = EngineNativeServices {
        registry: NativeRegistry::empty(),
        state_reader: Arc::new(SelfContractStateReader {
            contract: contract.clone(),
        }),
        witness_hash_resolver: Arc::new(NoopResolver),
        policy_hash: UInt160::zero(),
        default_exec_fee_factor: 30,
        default_storage_price: 100_000,
    };

    let mut tx = Transaction::new();
    tx.set_script(vec![OpCode::RET.byte()]);
    tx.set_signers(vec![Signer::new(
        contract_hash,
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    let container: Arc<dyn Verifiable> = Arc::new(tx);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(container),
        snapshot,
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        services,
    )
    .expect("create engine");

    engine.put_contract_cache(contract_hash, contract);
    let mut entry = ScriptBuilder::new();
    emit_self_call(&mut entry, &contract_hash, entry_method, CallFlags::ALL);
    entry.emit_opcode(OpCode::RET);
    engine
        .load_script(entry.to_array(), CallFlags::ALL, None)
        .expect("load entry script");

    (engine, contract_hash)
}

fn emit_self_call(sb: &mut ScriptBuilder, hash: &UInt160, method: &str, flags: CallFlags) {
    // C# pops args, call_flags, method, hash; script pushes reverse or in order?
    // System.Contract.Call pops: script_hash, method, call_flags, args.
    sb.emit_opcode(OpCode::NEWARRAY0); // args (last popped)
    sb.emit_push_int(i64::from(flags.bits())); // call_flags
    sb.emit_push(method.as_bytes()); // method
    sb.emit_push(&hash.as_bytes()); // script_hash (first popped)
    sb.emit_syscall("System.Contract.Call")
        .expect("Contract.Call");
}

fn emit_put(sb: &mut ScriptBuilder, key: &[u8], value: &[u8]) {
    sb.emit_push(value);
    sb.emit_push(key);
    sb.emit_syscall("System.Storage.GetContext")
        .expect("Storage.GetContext");
    sb.emit_syscall("System.Storage.Put").expect("Storage.Put");
}

#[test]
fn dynamic_self_call_commits_inner_and_subsequent_outer_storage() {
    let hash = UInt160::from_bytes(&[0x42u8; 20]).expect("hash");
    let mut sb = ScriptBuilder::new();

    // outer @ 0:
    emit_self_call(&mut sb, &hash, "inner", CallFlags::ALL);
    sb.emit_opcode(OpCode::DROP); // drop Void null return
    emit_put(&mut sb, b"outer_key", b"outer_val");
    sb.emit_push_int(7);
    sb.emit_opcode(OpCode::RET);

    // inner @ inner_offset:
    let inner_offset = sb.len();
    emit_put(&mut sb, b"inner_key", b"inner_val");
    sb.emit_opcode(OpCode::RET);

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let (mut engine, _) = build_contract_and_engine(
        Arc::clone(&snapshot),
        sb.to_array(),
        &[
            MethodSpec {
                name: "outer",
                offset: 0,
                return_type: "Integer",
                safe: false,
            },
            MethodSpec {
                name: "inner",
                offset: inner_offset,
                return_type: "Void",
                safe: false,
            },
        ],
        "outer",
    );

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert_eq!(
        snapshot
            .get(&StorageKey::new(CONTRACT_ID, b"inner_key".to_vec()))
            .expect("inner write persisted")
            .value_bytes()
            .as_ref(),
        b"inner_val"
    );
    assert_eq!(
        snapshot
            .get(&StorageKey::new(CONTRACT_ID, b"outer_key".to_vec()))
            .expect("outer write persisted after self-call")
            .value_bytes()
            .as_ref(),
        b"outer_val"
    );
}

#[test]
fn void_dynamic_self_call_pushes_null_and_safe_self_call_restores_flags() {
    let hash = UInt160::from_bytes(&[0x42u8; 20]).expect("hash");
    let mut sb = ScriptBuilder::new();

    // outer @ 0: calls safe void `inner` with READ_ONLY, then writes storage and returns inner's return (Null).
    emit_self_call(&mut sb, &hash, "inner", CallFlags::READ_ONLY);
    emit_put(&mut sb, b"flag_key", b"after_ok");
    sb.emit_opcode(OpCode::RET);

    // inner @ inner_offset (safe void)
    let inner_offset = sb.len();
    sb.emit_opcode(OpCode::RET);

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let (mut engine, _) = build_contract_and_engine(
        Arc::clone(&snapshot),
        sb.to_array(),
        &[
            MethodSpec {
                name: "outer",
                offset: 0,
                return_type: "Any",
                safe: false,
            },
            MethodSpec {
                name: "inner",
                offset: inner_offset,
                return_type: "Void",
                safe: true,
            },
        ],
        "outer",
    );

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert_eq!(engine.result_stack().len(), 1);
    assert_eq!(
        engine.result_stack().peek(0).ok(),
        Some(&StackItem::Null),
        "void dynamic self-call must push Null onto caller stack"
    );
    assert_eq!(
        snapshot
            .get(&StorageKey::new(CONTRACT_ID, b"flag_key".to_vec()))
            .expect("outer write succeeded after READ_ONLY self-call")
            .value_bytes()
            .as_ref(),
        b"after_ok"
    );
}

#[test]
fn caught_exception_in_dynamic_self_call_rolls_back_inner_storage_and_notifications() {
    let hash = UInt160::from_bytes(&[0x42u8; 20]).expect("hash");

    // Prebuild `call inner` bytes so we know exact TRY offset.
    let mut try_body = ScriptBuilder::new();
    emit_self_call(&mut try_body, &hash, "inner", CallFlags::ALL);
    try_body.emit_opcode(OpCode::DROP);
    let body_bytes = try_body.to_array();

    let mut catch_body = ScriptBuilder::new();
    catch_body.emit_opcode(OpCode::DROP); // drop exception
    emit_put(&mut catch_body, b"kept", b"good");
    catch_body.emit_opcode(OpCode::NEWARRAY0);
    catch_body.emit_push(b"outer_event");
    catch_body.emit_syscall("System.Runtime.Notify").unwrap();
    let catch_bytes = catch_body.to_array();

    let mut sb = ScriptBuilder::new();
    // TRY(catch_off, 0)
    let catch_off = (3 + body_bytes.len() + 2) as i8;
    let end_off = (2 + catch_bytes.len() + 2) as i8;
    sb.emit_raw(&[OpCode::TRY.byte(), catch_off as u8, 0]);
    sb.emit_raw(&body_bytes);
    sb.emit_raw(&[OpCode::ENDTRY.byte(), end_off as u8]);
    sb.emit_raw(&catch_bytes);
    sb.emit_raw(&[OpCode::ENDTRY.byte(), 2]);
    sb.emit_opcode(OpCode::RET);

    // inner @ inner_offset: write + notify + THROW
    let inner_offset = sb.len();
    emit_put(&mut sb, b"rolled_back", b"bad");
    sb.emit_opcode(OpCode::NEWARRAY0);
    sb.emit_push(b"inner_event");
    sb.emit_syscall("System.Runtime.Notify").unwrap();
    sb.emit_push(b"boom");
    sb.emit_opcode(OpCode::THROW);

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let (mut engine, _) = build_contract_and_engine(
        Arc::clone(&snapshot),
        sb.to_array(),
        &[
            MethodSpec {
                name: "outer",
                offset: 0,
                return_type: "Void",
                safe: false,
            },
            MethodSpec {
                name: "inner",
                offset: inner_offset,
                return_type: "Void",
                safe: false,
            },
        ],
        "outer",
    );

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert!(
        snapshot
            .get(&StorageKey::new(CONTRACT_ID, b"rolled_back".to_vec()))
            .is_none(),
        "inner writes before THROW must roll back"
    );
    assert_eq!(
        snapshot
            .get(&StorageKey::new(CONTRACT_ID, b"kept".to_vec()))
            .expect("outer catch write persisted")
            .value_bytes()
            .as_ref(),
        b"good"
    );
    let event_names: Vec<&str> = engine
        .notifications()
        .iter()
        .map(|n| n.event_name.as_str())
        .collect();
    assert_eq!(event_names, vec!["outer_event"]);
}

#[test]
fn runtime_load_script_initializes_invocation_counter_once() {
    let mut inner = ScriptBuilder::new();
    inner
        .emit_syscall("System.Runtime.GetInvocationCounter")
        .unwrap();
    inner.emit_opcode(OpCode::RET);
    let inner_bytes = inner.to_array();

    let mut outer = ScriptBuilder::new();
    // 1st LoadScript -> pushes counter (1)
    outer.emit_push_int(0);
    outer.emit_opcode(OpCode::NEWARRAY);
    outer.emit_push_int(i64::from(CallFlags::ALL.bits()));
    outer.emit_push(&inner_bytes);
    outer.emit_syscall("System.Runtime.LoadScript").unwrap();
    // 2nd LoadScript -> C# TryAdd keeps counter at 1
    outer.emit_push_int(0);
    outer.emit_opcode(OpCode::NEWARRAY);
    outer.emit_push_int(i64::from(CallFlags::ALL.bits()));
    outer.emit_push(&inner_bytes);
    outer.emit_syscall("System.Runtime.LoadScript").unwrap();
    outer.emit_opcode(OpCode::ADD);
    outer.emit_opcode(OpCode::RET);

    let (mut engine, _) = build_contract_and_engine(
        Arc::new(PersistenceDataCache::new(false)),
        outer.to_array(),
        &[MethodSpec {
            name: "outer",
            offset: 0,
            return_type: "Integer",
            safe: false,
        }],
        "outer",
    );

    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert_eq!(
        engine
            .result_stack()
            .peek(0)
            .expect("result")
            .as_integer()
            .expect("integer"),
        2.into()
    );
}
