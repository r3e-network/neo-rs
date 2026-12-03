//!
//! tests.rs - Tests for PolicyContract
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/tests.rs`.
//! Test names preserved verbatim.
//!
//! Import adaptation:
//! - `crate::hardfork::HardforkManager` → `neo_protocol::HardforkManager`
//! - `crate::ledger::{Block, BlockHeader, create_genesis_block}` → `neo_protocol::execution::{Block, BlockHeader}` + `crate::genesis::create_genesis_block`
//! - `crate::neo_vm::StackItem` → `neo_vm::StackItem`
//! - `crate::network::p2p::payloads::{...}` → `neo_protocol::payloads::{...}`
//! - `crate::persistence::PersistenceDataCache` → `neo_storage::persistence::PersistenceDataCache`
//! - `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`
//! - `crate::script_builder::ScriptBuilder` → `neo_vm::ScriptBuilder`
//! - `crate::smart_contract::application_engine::ApplicationEngine` → `neo_smart_contract::application_engine::ApplicationEngine`
//! - `crate::smart_contract::binary_serializer::BinarySerializer` → `neo_vm::BinarySerializer`
//! - `crate::smart_contract::call_flags::CallFlags` → `neo_primitives::CallFlags`
//! - `crate::smart_contract::contract::Contract` → `neo_smart_contract::contract::Contract`
//! - `crate::smart_contract::iterators::IteratorInterop` → `neo_smart_contract::iterators::IteratorInterop`
//! - `crate::smart_contract::iterators::iterator::StorageIterator` → `neo_smart_contract::iterators::StorageIterator`
//! - `crate::smart_contract::native::{...}` → `crate::native::{...}`
//! - `crate::smart_contract::storage_key::StorageKey` → `neo_storage::StorageKey`
//! - `crate::smart_contract::trigger_type::TriggerType` → `neo_primitives::trigger_type::TriggerType`
//! - `crate::{UInt160, UInt256, Verifiable}` → `neo_primitives::{UInt160, UInt256, Verifiable}`
//! - `crate::error::CoreResult` → `neo_smart_contract::error::CoreResult`
//! - `crate::smart_contract::application_engine::FEE_FACTOR` → `neo_smart_contract::application_engine::FEE_FACTOR`
//! - `crate::smart_contract::native::fungible_token::PREFIX_ACCOUNT` → `crate::native::fungible_token::PREFIX_ACCOUNT`
//! - `crate::persistence::StorageItem` → `neo_storage::StorageItem`
//!
//! NOTE (handoff): `hex::decode` is used below but `hex` is not yet a
//! dev-dependency of neo-native-contracts. Task-89 owns Cargo.toml.
//!
//! Task-191: `create_genesis_block` now lives in this crate (`crate::genesis`) and
//! returns `neo_protocol::payloads::Block` directly, so the former field-by-field
//! transcription out of neo-core's ledger `Block` is gone and the
//! `neo-native-contracts` → `neo-core` dev-edge is retired.

use super::*;
use crate::genesis::create_genesis_block;
use crate::native::{
    AccountState, ContractManagement, GasToken, NativeContract, NativeHelpers, NeoToken,
    TreasuryContract,
};
use neo_cryptography::Hex;
use neo_primitives::CallFlags;
use neo_primitives::TransactionAttributeType;
use neo_primitives::trigger_type::TriggerType;
use neo_primitives::{UInt160, UInt256, Verifiable};
use neo_protocol::HardforkManager;
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::conversions::convert_ledger_block;
use neo_protocol::execution::{Block, BlockHeader};
use neo_protocol::payloads::{Signer, Transaction, Witness, WitnessScope};
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::iterators::IteratorInterop;
use neo_smart_contract::iterators::iterator::StorageIterator;
use neo_storage::StorageKey;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::BinarySerializer;
use neo_vm::ScriptBuilder;
use neo_vm::StackItem;
use neo_vm::{ExecutionEngineLimits, OpCode, StackValue, VmState as VMState};
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};
use std::sync::Arc;

#[test]
fn whitelist_stack_value_roundtrip() {
    let bytes = Hex::try_decode("1122334455667788990011223344556677889900").unwrap();
    let contract_hash = UInt160::from_bytes(&bytes).unwrap();
    let method = "testMethod";
    let arg_count = 3;
    let fixed_fee = 123456789;

    let wl = WhitelistedContract {
        contract_hash,
        method: method.to_string(),
        arg_count,
        fixed_fee,
    };

    let bytes = BinarySerializer::serialize_stack_value(
        &wl.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .unwrap();
    let decoded_value = BinarySerializer::deserialize_stack_value(&bytes).unwrap();

    let mut decoded = WhitelistedContract::default();
    decoded.from_stack_value(decoded_value).unwrap();

    assert_eq!(wl, decoded);
}

#[test]
fn whitelisted_contract_projects_to_neo_vm_rs_stack_value() {
    let bytes = Hex::try_decode("1122334455667788990011223344556677889900").unwrap();
    let contract_hash = UInt160::from_bytes(&bytes).unwrap();
    let contract = WhitelistedContract {
        contract_hash,
        method: "transfer".to_string(),
        arg_count: 3,
        fixed_fee: 123456789,
    };

    assert_eq!(
        contract.to_stack_value(),
        StackValue::Struct(vec![
            StackValue::ByteString(contract_hash.to_bytes()),
            StackValue::ByteString(b"transfer".to_vec()),
            StackValue::Integer(3),
            StackValue::Integer(123456789),
        ])
    );
}

#[test]
fn whitelisted_contract_reads_from_neo_vm_rs_stack_value() {
    let bytes = Hex::try_decode("3344556677889900112233445566778899001122").unwrap();
    let contract_hash = UInt160::from_bytes(&bytes).unwrap();
    let mut contract = WhitelistedContract::default();

    contract
        .from_stack_value(StackValue::Struct(vec![
            StackValue::ByteString(contract_hash.to_bytes()),
            StackValue::ByteString(b"balanceOf".to_vec()),
            StackValue::Integer(1),
            StackValue::Integer(42),
        ]))
        .unwrap();

    assert_eq!(contract.contract_hash, contract_hash);
    assert_eq!(contract.method, "balanceOf");
    assert_eq!(contract.arg_count, 1);
    assert_eq!(contract.fixed_fee, 42);
}

const TEST_GAS_LIMIT: i64 = 5_000_000_000;

fn settings_all_active() -> ProtocolSettings {
    // MainNet base supplies the standby committee required by committee-only
    // methods; every hardfork is force-enabled for the tested code paths.
    let mut settings = ProtocolSettings::mainnet();
    let mut hardforks = std::collections::HashMap::new();
    for &hardfork in HardforkManager::all() {
        hardforks.insert(hardfork, 0);
    }
    settings.hardforks = hardforks;
    settings
}

fn make_snapshot_with_genesis(settings: &ProtocolSettings) -> Arc<PersistenceDataCache> {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = create_genesis_block(settings);

    let mut on_persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist engine");
    on_persist.native_on_persist().expect("native on persist");

    let mut post_persist = ApplicationEngine::new(
        TriggerType::PostPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis),
        settings.clone(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("post persist engine");
    post_persist
        .native_post_persist()
        .expect("native post persist");

    snapshot
}

fn make_block(index: u32, timestamp: u64) -> Block {
    let header = BlockHeader::new(
        0,
        UInt256::zero(),
        UInt256::zero(),
        timestamp,
        0,
        index,
        0,
        UInt160::zero(),
        vec![Witness::empty()],
    );
    Block::new(header, Vec::new())
}

fn make_engine(
    snapshot: Arc<PersistenceDataCache>,
    settings: ProtocolSettings,
    signers: Vec<Signer>,
    persisting_block: Option<Block>,
) -> ApplicationEngine {
    let container = if signers.is_empty() {
        None
    } else {
        let mut tx = Transaction::new();
        tx.set_signers(signers);
        tx.set_witnesses(vec![Witness::empty(); tx.signers().len()]);
        tx.set_script(vec![OpCode::NOP.byte()]);
        Some(Arc::new(tx) as Arc<dyn Verifiable>)
    };

    ApplicationEngine::new(
        TriggerType::Application,
        container,
        snapshot,
        persisting_block.map(convert_ledger_block),
        settings,
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine")
}

fn make_engine_with_script(
    snapshot: Arc<PersistenceDataCache>,
    settings: ProtocolSettings,
    signers: Vec<Signer>,
    persisting_block: Option<Block>,
    script: Vec<u8>,
) -> ApplicationEngine {
    let mut tx = Transaction::new();
    tx.set_signers(signers);
    tx.set_witnesses(vec![Witness::empty(); tx.signers().len()]);
    tx.set_script(script.clone());

    let container: Arc<dyn Verifiable> = Arc::new(tx);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(container),
        snapshot,
        persisting_block.map(convert_ledger_block),
        settings,
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");

    engine
        .load_script(script, CallFlags::ALL, None)
        .expect("load script");
    engine
}

fn committee_address(settings: &ProtocolSettings, snapshot: &PersistenceDataCache) -> UInt160 {
    NativeHelpers::committee_address(settings, Some(snapshot))
}

struct PolicyTestHarness {
    settings: ProtocolSettings,
    snapshot: Arc<PersistenceDataCache>,
    block: Block,
    policy: PolicyContract,
}

impl PolicyTestHarness {
    fn new() -> Self {
        let settings = settings_all_active();
        let snapshot = make_snapshot_with_genesis(&settings);
        let block = make_block(1000, 1_000);
        let policy = PolicyContract::new();
        Self {
            settings,
            snapshot,
            block,
            policy,
        }
    }

    fn unsigned_engine(&self) -> ApplicationEngine {
        make_engine(
            Arc::clone(&self.snapshot),
            self.settings.clone(),
            Vec::new(),
            Some(self.block.clone()),
        )
    }

    fn committee_engine(&self) -> ApplicationEngine {
        make_engine(
            Arc::clone(&self.snapshot),
            self.settings.clone(),
            vec![Signer::new(
                committee_address(&self.settings, self.snapshot.as_ref()),
                WitnessScope::GLOBAL,
            )],
            Some(self.block.clone()),
        )
    }

    fn committee_engine_without_block(&self) -> ApplicationEngine {
        self.signer_engine_without_block(committee_address(&self.settings, self.snapshot.as_ref()))
    }

    fn signer_engine_without_block(&self, signer: UInt160) -> ApplicationEngine {
        make_engine(
            Arc::clone(&self.snapshot),
            self.settings.clone(),
            vec![Signer::new(signer, WitnessScope::GLOBAL)],
            None,
        )
    }

    fn call_policy(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> neo_smart_contract::error::CoreResult<Vec<u8>> {
        engine.call_native_contract(self.policy.hash(), method, args)
    }

    fn get_i64(&self, engine: &mut ApplicationEngine, method: &str, args: &[Vec<u8>]) -> i64 {
        let ret = self.call_policy(engine, method, args).expect(method);
        bytes_to_i64(&ret)
    }
}

macro_rules! policy_scalar_setter_test {
    (
        fn $name:ident;
        setter: $setter:literal,
        valid: [$($valid_arg:expr),* $(,)?],
        getter: $getter:literal,
        getter_args: [$($getter_arg:expr),* $(,)?],
        default: $default:expr,
        expected: $expected:expr
        $(, invalid: [$( [$($invalid_arg:expr),* $(,)?] ),* $(,)?])?
        $(,)?
    ) => {
        #[test]
        fn $name() {
            let harness = PolicyTestHarness::new();
            let valid_args = vec![$($valid_arg),*];
            let getter_args = vec![$($getter_arg),*];

            let mut engine = harness.unsigned_engine();
            let result = harness.call_policy(&mut engine, $setter, &valid_args);
            assert!(result.is_err());
            assert_eq!(harness.get_i64(&mut engine, $getter, &getter_args), $default);

            let mut engine = harness.committee_engine();
            $(
                $(
                    let invalid_args = vec![$($invalid_arg),*];
                    let result = harness.call_policy(&mut engine, $setter, &invalid_args);
                    assert!(result.is_err());
                    assert_eq!(harness.get_i64(&mut engine, $getter, &getter_args), $default);
                )*
            )?

            let ret = harness
                .call_policy(&mut engine, $setter, &valid_args)
                .expect($setter);
            assert!(ret.is_empty());
            assert_eq!(harness.get_i64(&mut engine, $getter, &getter_args), $expected);
        }
    };
}

fn almost_full_committee_address(
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
) -> UInt160 {
    let committee = NeoToken::new()
        .committee_from_snapshot(snapshot)
        .filter(|members| !members.is_empty())
        .unwrap_or_else(|| settings.standby_committee.clone());
    let len = committee.len();
    let min = std::cmp::max(1, len.saturating_sub((len.saturating_sub(1)) / 2));
    let m = std::cmp::max(min, len.saturating_sub(2));
    Contract::create_multi_sig_contract(m, &committee).script_hash()
}

fn int_arg_i64(value: i64) -> Vec<u8> {
    StackItem::from_int(value)
        .as_bytes()
        .expect("integer bytes")
}

fn int_arg_u32(value: u32) -> Vec<u8> {
    StackItem::from_int(value as i64)
        .as_bytes()
        .expect("integer bytes")
}

fn int_arg_u8(value: u8) -> Vec<u8> {
    StackItem::from_int(value as i64)
        .as_bytes()
        .expect("integer bytes")
}

fn bytes_to_i64(bytes: &[u8]) -> i64 {
    StackItem::from_byte_string(bytes.to_vec())
        .as_int()
        .expect("int")
        .to_i64()
        .expect("i64")
}

fn bytes_to_bool(bytes: &[u8]) -> bool {
    StackItem::from_byte_string(bytes.to_vec())
        .as_bool()
        .expect("bool")
}

fn emit_dynamic_call(
    builder: &mut ScriptBuilder,
    contract_hash: &UInt160,
    method: &str,
    args: &[Vec<u8>],
) {
    for arg in args {
        builder.emit_push_byte_array(arg);
    }
    builder.emit_push_int(args.len() as i64);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(CallFlags::ALL.bits() as i64);
    builder.emit_push_string(method);
    builder.emit_push_byte_array(&contract_hash.to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .expect("System.Contract.Call syscall");
}

#[test]
fn policy_dispatch_method_covers_declared_metadata_names() {
    let policy = PolicyContract::new();
    let mut engine = make_engine(
        Arc::new(PersistenceDataCache::new(false)),
        settings_all_active(),
        Vec::new(),
        None,
    );
    let mut names = std::collections::BTreeSet::new();

    for method in policy.methods() {
        if !names.insert(method.name.clone()) {
            continue;
        }

        if let Err(err) = policy.dispatch_method(&mut engine, &method.name, &[]) {
            assert!(
                !err.to_string().contains("Unknown method:"),
                "declared method {} did not dispatch: {err}",
                method.name
            );
        }
    }

    let err = policy
        .dispatch_method(&mut engine, "__missing__", &[])
        .expect_err("unknown method");
    assert!(
        err.to_string().contains("Unknown method: __missing__"),
        "unexpected error: {err}"
    );
}

#[test]
fn faun_empty_snapshot_exec_fee_defaults_keep_their_units() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        settings_all_active(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    let policy = PolicyContract::new();

    let legacy = policy
        .get_exec_fee_factor(&mut engine)
        .expect("legacy exec fee factor");
    let pico = policy
        .get_exec_pico_fee_factor(&mut engine)
        .expect("pico exec fee factor");

    assert_eq!(
        BigInt::from_signed_bytes_le(&legacy).to_u32(),
        Some(PolicyContract::DEFAULT_EXEC_FEE_FACTOR)
    );
    assert_eq!(
        BigInt::from_signed_bytes_le(&pico).to_u32(),
        Some(
            PolicyContract::DEFAULT_EXEC_FEE_FACTOR
                * neo_smart_contract::application_engine::FEE_FACTOR as u32
        )
    );
}

#[test]
fn on_persist_engine_defers_policy_initialize_until_native_on_persist() {
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfFaun, 10);
    // `ProtocolSettings::default()` normalizes every leading configuration-managed
    // hardfork to genesis, Huyao included. Huyao is the last configuration-managed
    // hardfork, so once it is enabled the heights come from Policy storage; keep it
    // ahead of this block so the configuration path remains under test.
    settings.hardforks.insert(Hardfork::HfHuyao, 1_000_000);

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let key = PolicyContract::exec_fee_factor_key();
    assert!(snapshot.as_ref().try_get(&key).is_none());

    let block = make_block(10, 1_000);
    let mut engine = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(convert_ledger_block(block)),
        settings,
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist engine");

    engine.native_on_persist().expect("native on persist");

    let value = snapshot
        .as_ref()
        .try_get(&key)
        .map(|item| BigInt::from_signed_bytes_le(&item.to_value()))
        .and_then(|value| value.to_u32())
        .expect("scaled exec fee factor");

    assert_eq!(
        value,
        PolicyContract::DEFAULT_EXEC_FEE_FACTOR
            * neo_smart_contract::application_engine::FEE_FACTOR as u32,
    );
}

#[test]
fn check_default() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::clone(&snapshot),
        None,
        settings,
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    let policy = PolicyContract::new();

    let ret = engine
        .call_native_contract(policy.hash(), "getFeePerByte", &[])
        .expect("getFeePerByte");
    assert_eq!(
        bytes_to_i64(&ret),
        PolicyContract::DEFAULT_FEE_PER_BYTE as i64
    );

    let attr = TransactionAttributeType::Conflicts as u8;
    let ret = engine
        .call_native_contract(policy.hash(), "getAttributeFee", &[int_arg_u8(attr)])
        .expect("getAttributeFee");
    assert_eq!(
        bytes_to_i64(&ret),
        PolicyContract::DEFAULT_ATTRIBUTE_FEE as i64
    );

    let invalid = u8::MAX;
    let result =
        engine.call_native_contract(policy.hash(), "getAttributeFee", &[int_arg_u8(invalid)]);
    assert!(result.is_err());
}

#[test]
fn check_set_attribute_fee() {
    let harness = PolicyTestHarness::new();
    let attr = TransactionAttributeType::Conflicts as u8;

    let mut engine = harness.unsigned_engine();
    let result = harness.call_policy(
        &mut engine,
        "setAttributeFee",
        &[int_arg_u8(attr), int_arg_u32(100_500)],
    );
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getAttributeFee", &[int_arg_u8(attr)]),
        0
    );

    let mut engine = harness.committee_engine();
    let result = harness.call_policy(
        &mut engine,
        "setAttributeFee",
        &[int_arg_u8(attr), int_arg_u32(1_100_000_000)],
    );
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getAttributeFee", &[int_arg_u8(attr)]),
        0
    );

    let ret = harness
        .call_policy(
            &mut engine,
            "setAttributeFee",
            &[int_arg_u8(attr), int_arg_u32(300_300)],
        )
        .expect("setAttributeFee");
    assert!(ret.is_empty());
    assert_eq!(
        harness.get_i64(&mut engine, "getAttributeFee", &[int_arg_u8(attr)]),
        300_300
    );

    let ret = harness
        .call_policy(
            &mut engine,
            "setAttributeFee",
            &[int_arg_u8(attr), int_arg_u32(0)],
        )
        .expect("setAttributeFee");
    assert!(ret.is_empty());
    assert_eq!(
        harness.get_i64(&mut engine, "getAttributeFee", &[int_arg_u8(attr)]),
        0
    );
}

policy_scalar_setter_test! {
    fn check_set_fee_per_byte;
    setter: "setFeePerByte",
    valid: [int_arg_i64(1)],
    getter: "getFeePerByte",
    getter_args: [],
    default: PolicyContract::DEFAULT_FEE_PER_BYTE as i64,
    expected: 1,
}

policy_scalar_setter_test! {
    fn check_set_base_exec_fee;
    setter: "setExecFeeFactor",
    valid: [int_arg_u32(500_000)],
    getter: "getExecFeeFactor",
    getter_args: [],
    default: PolicyContract::DEFAULT_EXEC_FEE_FACTOR as i64,
    expected: 50,
    invalid: [[int_arg_u32(1_005_000_000)]],
}

#[test]
fn recover_fund_requires_allow_call_permissions() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();
    let gas = GasToken::new();
    let blocked_account =
        UInt160::parse("0xa400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("blocked account");
    let block = make_block(2000, 31_536_001_000);

    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings,
        Vec::new(),
        Some(block),
        vec![OpCode::RET.byte()],
    );

    let state = engine.current_execution_state().expect("execution state");
    {
        let mut state = state.lock();
        state.call_flags = CallFlags::STATES | CallFlags::ALLOW_NOTIFY;
    }
    engine.refresh_context_tracking().expect("refresh context");

    let err = engine
        .call_native_contract(
            policy.hash(),
            "recoverFund",
            &[blocked_account.to_bytes(), gas.hash().to_bytes()],
        )
        .expect_err("recoverFund should require ALLOW_CALL permissions");
    assert!(
        err.to_string()
            .contains("do not satisfy required permissions"),
        "unexpected error: {err}"
    );
}

#[test]
fn check_recover_funds_complete_flow() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();
    let gas = GasToken::new();

    let committee = committee_address(&settings, snapshot.as_ref());
    let almost_full = almost_full_committee_address(&settings, snapshot.as_ref());

    let blocked_account =
        UInt160::parse("0xa400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("blocked account");
    let start_time = 1_000_000u64;
    let required_time = 365u64 * 24 * 60 * 60 * 1_000;
    let finish_time = start_time + required_time + 1_000;

    let block_start = make_block(1000, start_time);
    let block_finish = make_block(2000, finish_time);

    // Without signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block_start.clone()),
    );
    let result = engine.call_native_contract(
        policy.hash(),
        "recoverFund",
        &[blocked_account.to_bytes(), gas.hash().to_bytes()],
    );
    assert!(result.is_err());

    // Block account.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block_start.clone()),
    );
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[blocked_account.to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));

    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &blocked_account)
            .expect("is blocked")
    );

    // Set GAS balance for blocked account.
    let gas_balance = BigInt::from(50_000) * BigInt::from(10u8).pow(u32::from(gas.decimals()));
    let gas_key = StorageKey::create_with_uint160(
        gas.id(),
        crate::native::fungible_token::PREFIX_ACCOUNT,
        &blocked_account,
    );
    let gas_state = AccountState::with_balance(gas_balance.clone());
    let gas_bytes = BinarySerializer::serialize_stack_value(
        &gas_state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize account state");
    snapshot.add(gas_key, neo_storage::StorageItem::from_bytes(gas_bytes));
    assert_eq!(
        gas.balance_of_snapshot(snapshot.as_ref(), &blocked_account),
        gas_balance
    );

    // Recover funds with almost-full committee.
    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(almost_full, WitnessScope::GLOBAL)],
        Some(block_finish.clone()),
        vec![OpCode::NOP.byte()],
    );
    let recover_ret = engine
        .call_native_contract(
            policy.hash(),
            "recoverFund",
            &[blocked_account.to_bytes(), gas.hash().to_bytes()],
        )
        .expect("recoverFund");
    assert_eq!(recover_ret, vec![1]);

    let engine_snapshot = engine.snapshot_cache();
    assert!(
        gas.balance_of_snapshot(engine_snapshot.as_ref(), &blocked_account)
            .is_zero()
    );
    let treasury_balance =
        gas.balance_of_snapshot(engine_snapshot.as_ref(), &TreasuryContract::new().hash());
    assert!(treasury_balance >= gas_balance);
}

policy_scalar_setter_test! {
    fn check_set_storage_price;
    setter: "setStoragePrice",
    valid: [int_arg_u32(300_300)],
    getter: "getStoragePrice",
    getter_args: [],
    default: PolicyContract::DEFAULT_STORAGE_PRICE as i64,
    expected: 300_300,
    invalid: [[int_arg_u32(100_000_000)]],
}

#[test]
fn check_set_max_valid_until_block_increment() {
    let harness = PolicyTestHarness::new();

    let mut engine = harness.unsigned_engine();
    let result = harness.call_policy(
        &mut engine,
        "setMaxValidUntilBlockIncrement",
        &[int_arg_u32(123)],
    );
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxValidUntilBlockIncrement", &[]),
        5760
    );

    let mut engine = harness.committee_engine();
    let result = harness.call_policy(
        &mut engine,
        "setMaxValidUntilBlockIncrement",
        &[int_arg_u32(100_000_000)],
    );
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxValidUntilBlockIncrement", &[]),
        5760
    );

    let ret = harness
        .call_policy(
            &mut engine,
            "setMaxValidUntilBlockIncrement",
            &[int_arg_u32(123)],
        )
        .expect("setMaxValidUntilBlockIncrement");
    assert!(ret.is_empty());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxValidUntilBlockIncrement", &[]),
        123
    );

    // Update MaxTraceableBlocks for further test.
    let ret = harness
        .call_policy(&mut engine, "setMaxTraceableBlocks", &[int_arg_u32(6000)])
        .expect("setMaxTraceableBlocks");
    assert!(ret.is_empty());

    // Set MaxValidUntilBlockIncrement >= MaxTraceableBlocks should fail.
    let result = harness.call_policy(
        &mut engine,
        "setMaxValidUntilBlockIncrement",
        &[int_arg_u32(6000)],
    );
    assert!(result.is_err());
}

policy_scalar_setter_test! {
    fn check_set_milliseconds_per_block;
    setter: "setMillisecondsPerBlock",
    valid: [int_arg_u32(3_000)],
    getter: "getMillisecondsPerBlock",
    getter_args: [],
    // C# PolicyContract.InitializeAsync seeds the stored value from
    // ProtocolSettings.MillisecondsPerBlock; the MainNet preset runs 15s blocks.
    default: 15_000,
    expected: 3_000,
    invalid: [[int_arg_u32(30_001)], [int_arg_u32(0)]],
}

#[test]
fn check_block_account() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let block = make_block(1000, 1_000);
    let policy = PolicyContract::new();

    // Without signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block.clone()),
    );
    let account_a =
        UInt160::parse("0xa400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("account a");
    let result =
        engine.call_native_contract(policy.hash(), "blockAccount", &[account_a.to_bytes()]);
    assert!(result.is_err());

    // With signature.
    let committee = committee_address(&settings, snapshot.as_ref());
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account_a.to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));

    // Same account.
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account_a.to_bytes()])
        .expect("blockAccount");
    assert!(!bytes_to_bool(&ret));

    // Account B.
    let account_b =
        UInt160::parse("0xb400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("account b");
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account_b.to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));

    assert!(
        !policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );
    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &account_a)
            .expect("is blocked")
    );
    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &account_b)
            .expect("is blocked")
    );
}

#[test]
fn check_block_account_faun_pre_blocked_migrates_timestamp() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let block = make_block(1000, 1_000);
    let policy = PolicyContract::new();
    let account = UInt160::parse("0xc400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("account");

    // Simulate pre-Faun blocked account (empty value stored)
    let storage_key = StorageKey::create_with_bytes(
        policy.id(),
        PolicyContract::PREFIX_BLOCKED_ACCOUNT,
        &account.to_bytes(),
    );
    snapshot.add(storage_key.clone(), StorageItem::from_bytes(Vec::new()));

    let committee = committee_address(&settings, snapshot.as_ref());
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );

    // Calling blockAccount under Faun on pre-blocked account must update timestamp and return true
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account.to_bytes()])
        .expect("blockAccount");
    assert!(
        bytes_to_bool(&ret),
        "first call on pre-blocked empty account must return true and update timestamp"
    );

    // Verify stored timestamp is non-empty and decodes to block timestamp (1_000)
    let item = snapshot.try_get(&storage_key).expect("storage item exists");
    assert!(!item.value().is_empty(), "timestamp must be non-empty");
    let recovered_time = num_bigint::BigInt::from_signed_bytes_le(item.value())
        .to_u64()
        .expect("valid u64 timestamp");
    assert_eq!(recovered_time, 1_000);

    // Second call on already migrated account must return false
    let ret2 = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account.to_bytes()])
        .expect("blockAccount");
    assert!(
        !bytes_to_bool(&ret2),
        "second call on migrated account must return false"
    );
}

#[test]
fn check_block_unblock_account() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let block = make_block(1000, 1_000);
    let policy = PolicyContract::new();
    let committee = committee_address(&settings, snapshot.as_ref());

    // Block without signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block.clone()),
    );
    let result =
        engine.call_native_contract(policy.hash(), "blockAccount", &[UInt160::zero().to_bytes()]);
    assert!(result.is_err());
    assert!(
        !policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );

    // Block with signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[UInt160::zero().to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));
    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );

    // Unblock without signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block.clone()),
    );
    let result = engine.call_native_contract(
        policy.hash(),
        "unblockAccount",
        &[UInt160::zero().to_bytes()],
    );
    assert!(result.is_err());
    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );

    // Unblock with signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );
    let ret = engine
        .call_native_contract(
            policy.hash(),
            "unblockAccount",
            &[UInt160::zero().to_bytes()],
        )
        .expect("unblockAccount");
    assert!(bytes_to_bool(&ret));
    assert!(
        !policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );
}

#[test]
fn check_set_max_traceable_blocks() {
    let harness = PolicyTestHarness::new();

    let mut engine = harness.unsigned_engine();
    let result = harness.call_policy(&mut engine, "setMaxTraceableBlocks", &[int_arg_u32(123)]);
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxTraceableBlocks", &[]),
        2_102_400
    );

    let mut engine = harness.committee_engine();
    let ret = harness
        .call_policy(&mut engine, "setMaxTraceableBlocks", &[int_arg_u32(5761)])
        .expect("setMaxTraceableBlocks");
    assert!(ret.is_empty());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxTraceableBlocks", &[]),
        5761
    );

    // Larger value should be prohibited.
    let result = harness.call_policy(&mut engine, "setMaxTraceableBlocks", &[int_arg_u32(5762)]);
    assert!(result.is_err());
}

#[test]
fn list_blocked_accounts() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let block = make_block(1000, 1_000);
    let policy = PolicyContract::new();
    let committee = committee_address(&settings, snapshot.as_ref());

    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[UInt160::zero().to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));

    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );

    let mut script = ScriptBuilder::new();
    emit_dynamic_call(&mut script, &policy.hash(), "getBlockedAccounts", &[]);
    script.emit_opcode(OpCode::RET);

    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block.clone()),
        script.to_array(),
    );

    engine.execute().expect("execute");
    assert_eq!(engine.state(), VMState::HALT);

    let item = engine.result_stack().peek(0).expect("result item");
    let iterator = item
        .as_interface::<IteratorInterop>()
        .expect("iterator interface");
    let iter_id = iterator.id();
    let storage_iter = engine
        .get_storage_iterator_mut(iter_id)
        .expect("storage iterator");
    assert!(storage_iter.next());
    let value = storage_iter.value();
    let bytes = value.as_bytes().expect("bytes");
    let account = UInt160::from_bytes(&bytes).expect("account");
    assert_eq!(account, UInt160::zero());
}

#[test]
fn white_list_fee() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();
    let neo = NeoToken::new();
    let committee = committee_address(&settings, snapshot.as_ref());

    let mut script = ScriptBuilder::new();
    emit_dynamic_call(
        &mut script,
        &neo.hash(),
        "balanceOf",
        &[committee.to_bytes()],
    );
    script.emit_opcode(OpCode::RET);
    let script = script.to_array();

    // Not whitelisted.
    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
        script.clone(),
    );
    engine.execute().expect("execute");
    assert_eq!(engine.state(), VMState::HALT);
    let result = engine
        .result_stack()
        .peek(0)
        .expect("result")
        .as_int()
        .expect("int");
    assert!(result.is_zero());
    // v3.11.2 dynamic pricing (all hardforks active): entry script opcodes
    // (13336) plus the native stub (3272) price units scaled by the exec fee
    // factor 30, the System.Contract.Call (2205000) and System.Contract.CallNative
    // (1130000) Huyao syscall prices, and the balanceOf CpuFee (1 << 15) scaled
    // the same way — ceil(femto / 1e7) = ceil(10835882.4) datoshi.
    assert_eq!(engine.fee_consumed(), 1_083_589);
    assert_eq!(
        policy
            .clean_whitelist(
                &mut engine,
                &ContractManagement::get_contract_from_snapshot(snapshot.as_ref(), &neo.hash())
                    .expect("contract")
                    .expect("state"),
            )
            .expect("clean whitelist"),
        0
    );
    assert!(engine.notifications().is_empty());

    // Whitelist.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
    );
    let snapshot_before_uncommitted_change = Arc::new(snapshot.fork_isolated());
    let shared_fee_cache = engine.native_contract_cache_handle();
    // Populate a negative fee-cache entry before changing the whitelist in the
    // same transaction. The setter must invalidate it before the next call.
    engine
        .call_native_contract(neo.hash(), "balanceOf", &[committee.to_bytes()])
        .expect("balanceOf before whitelist");
    engine
        .call_native_contract(
            policy.hash(),
            "setWhitelistFeeContract",
            &[
                neo.hash().to_bytes(),
                b"balanceOf".to_vec(),
                int_arg_u32(1),
                int_arg_i64(0),
            ],
        )
        .expect("setWhitelistFeeContract");

    assert_eq!(engine.notifications().len(), 1);
    let fee_before_whitelisted_call = engine.fee_consumed();
    engine
        .call_native_contract(neo.hash(), "balanceOf", &[committee.to_bytes()])
        .expect("whitelisted balanceOf after cached miss");
    assert_eq!(engine.fee_consumed(), fee_before_whitelisted_call);

    // A different engine over the pre-transaction snapshot must not observe the
    // speculative whitelist decision, even though it shares the block cache.
    let mut next_engine = make_engine(
        snapshot_before_uncommitted_change,
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
    )
    .with_native_contract_cache_handle(shared_fee_cache);
    let fee_before_uncommitted_call = next_engine.fee_consumed();
    next_engine
        .call_native_contract(neo.hash(), "balanceOf", &[committee.to_bytes()])
        .expect("balanceOf on isolated pre-transaction state");
    assert!(next_engine.fee_consumed() > fee_before_uncommitted_call);

    // Whitelisted.
    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
        script.clone(),
    );
    engine.execute().expect("execute");
    assert_eq!(engine.state(), VMState::HALT);
    let result = engine
        .result_stack()
        .peek(0)
        .expect("result")
        .as_int()
        .expect("int");
    assert!(result.is_zero());
    // Whitelisted: the callee context skips the stub opcodes, CallNative price
    // and CpuFee (fixed fee is 0), so only the entry opcodes and the
    // System.Contract.Call price are charged — ceil(665500800000 / 1e7).
    assert_eq!(engine.fee_consumed(), 66_551);

    // Clean whitelist.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
    );
    let count = policy
        .clean_whitelist(
            &mut engine,
            &ContractManagement::get_contract_from_snapshot(snapshot.as_ref(), &neo.hash())
                .expect("contract")
                .expect("state"),
        )
        .expect("clean whitelist");
    assert_eq!(count, 1);
    assert_eq!(engine.notifications().len(), 1);
}

#[test]
fn set_whitelist_fee_contract_negative_fixed_fee() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            NeoToken::new().hash().to_bytes(),
            b"balanceOf".to_vec(),
            int_arg_u32(1),
            int_arg_i64(-1),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_when_contract_not_found() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();
    let random_hash = UInt160::from_bytes(&[1u8; 20]).expect("hash");
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            random_hash.to_bytes(),
            b"transfer".to_vec(),
            int_arg_u32(3),
            int_arg_i64(10),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_when_contract_not_in_abi() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            NeoToken::new().hash().to_bytes(),
            b"noexists".to_vec(),
            int_arg_u32(0),
            int_arg_i64(10),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_when_arg_count_mismatch() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            NeoToken::new().hash().to_bytes(),
            b"transfer".to_vec(),
            int_arg_u32(0),
            int_arg_i64(10),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_when_not_committee() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.signer_engine_without_block(UInt160::zero());
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            NeoToken::new().hash().to_bytes(),
            b"transfer".to_vec(),
            int_arg_u32(4),
            int_arg_i64(10),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_set_contract() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();

    harness
        .call_policy(
            &mut engine,
            "setWhitelistFeeContract",
            &[
                NeoToken::new().hash().to_bytes(),
                b"balanceOf".to_vec(),
                int_arg_u32(1),
                int_arg_i64(123_456),
            ],
        )
        .expect("setWhitelistFeeContract");

    let fixed_fee = harness
        .policy
        .get_whitelisted_fee(
            harness.snapshot.as_ref(),
            &NeoToken::new().hash(),
            "balanceOf",
            1,
        )
        .expect("get whitelisted fee");
    assert_eq!(fixed_fee, Some(123_456));
}

#[test]
fn activate_hardfork_unknown_name_raises_csharp_unknown_hardfork_exception() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine();

    let error = harness
        .call_policy(
            &mut engine,
            "activateHardfork",
            &[b"HF_Basilisk".to_vec(), int_arg_u32(5)],
        )
        .expect_err("unknown hardfork must fault");
    assert_eq!(
        error.to_string(),
        "Unknown hardfork: HF_Basilisk. Update node software to the latest version to continue."
    );

    // C# `Blockchain.Persist` rethrows `UnknownHardforkException`, halting the
    // node. The engine exposes the typed name so the ledger can produce the
    // same halt; contract `THROW` text can never set it.
    assert_eq!(engine.fault_unknown_hardfork_name(), Some("HF_Basilisk"));
}

#[test]
fn activate_hardfork_unknown_name_requires_committee_first() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.signer_engine_without_block(UInt160::zero());

    let error = harness
        .call_policy(
            &mut engine,
            "activateHardfork",
            &[b"HF_Basilisk".to_vec(), int_arg_u32(5)],
        )
        .expect_err("non-committee caller must fault");

    // The committee check runs first (C# parity), so a random sender cannot
    // reach the unknown-hardfork branch and forge the node halt.
    assert!(!error.is_unknown_hardfork());
    assert_eq!(engine.fault_unknown_hardfork_name(), None);
}
