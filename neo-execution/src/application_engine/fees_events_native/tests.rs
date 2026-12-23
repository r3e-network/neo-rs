use super::*;
use crate::application_engine::{
    EngineNativeServices, NativeContract, NativeMethod, NativeRegistry, NativeStateReader,
    TEST_MODE_GAS, WitnessHashResolver,
};
use crate::error::CoreResult;
use neo_primitives::{CallFlags, ContractParameterType, TriggerType, Verifiable};
use neo_protocol::{ProtocolSettings, signer::Signer};
use neo_storage::persistence::PersistenceDataCache;
use std::sync::atomic::{AtomicBool, Ordering};

struct WhitelistReader {
    whitelisted: Arc<AtomicBool>,
}

impl NativeStateReader for WhitelistReader {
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
        Ok(self.whitelisted.load(Ordering::SeqCst).then_some(10))
    }
    fn oracle_original_signers(
        &self,
        _snapshot: &PersistenceDataCache,
        _id: u64,
    ) -> CoreResult<Option<Vec<Signer>>> {
        Ok(None)
    }
}

struct DummyResolver;
impl WitnessHashResolver for DummyResolver {
    fn resolve(
        &self,
        _verifiable: &dyn Verifiable,
        _snapshot: &PersistenceDataCache,
    ) -> Vec<UInt160> {
        Vec::new()
    }
}

struct TogglePolicyNative {
    hash: UInt160,
    whitelisted: Arc<AtomicBool>,
    methods: Vec<NativeMethod>,
}

impl NativeContract for TogglePolicyNative {
    fn id(&self) -> i32 {
        -7
    }
    fn hash(&self) -> UInt160 {
        self.hash
    }
    fn name(&self) -> &str {
        "PolicyContract"
    }
    fn methods(&self) -> &[NativeMethod] {
        &self.methods
    }
    fn invoke(
        &self,
        _engine: &mut ApplicationEngine,
        method: &str,
        _args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if method == "removeWhitelistFeeContract" {
            self.whitelisted.store(false, Ordering::SeqCst);
        }
        Ok(Vec::new())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[test]
fn remove_whitelist_fee_contract_invalidates_cached_whitelist_fee() {
    let policy_hash = UInt160::from_bytes(&[0x77; 20]).unwrap();
    let target_hash = UInt160::from_bytes(&[0x88; 20]).unwrap();
    let whitelisted = Arc::new(AtomicBool::new(true));

    let methods = vec![NativeMethod::new(
        "removeWhitelistFeeContract".to_string(),
        0,
        false,
        CallFlags::STATES.bits(),
        Vec::new(),
        ContractParameterType::Void,
    )];

    let mut registry = NativeRegistry::empty();
    registry.register(Arc::new(TogglePolicyNative {
        hash: policy_hash,
        whitelisted: Arc::clone(&whitelisted),
        methods,
    }));

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let engine_services = EngineNativeServices {
        registry,
        state_reader: Arc::new(WhitelistReader {
            whitelisted: Arc::clone(&whitelisted),
        }),
        witness_hash_resolver: Arc::new(DummyResolver),
        policy_hash,
        default_exec_fee_factor: 30,
        default_storage_price: 100_000,
    };

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        engine_services,
    )
    .expect("engine");

    // Neo v3.11.6 (PR #4928): runtime contract fee whitelist bypass has been removed,
    // so `whitelisted_native_fee` always returns `None` even if a mock reader advertises a fee.
    assert_eq!(
        engine
            .whitelisted_native_fee(target_hash, "transfer", 4)
            .expect("removed whitelist returns None"),
        None
    );
    engine
        .call_native_contract_inner(policy_hash, "removeWhitelistFeeContract", &[])
        .expect("removeWhitelistFeeContract");
    assert_eq!(
        engine
            .whitelisted_native_fee(target_hash, "transfer", 4)
            .expect("post-remove whitelist"),
        None
    );
}

#[test]
fn whitelist_fee_is_disabled_even_when_persisting_index_activates_faun() {
    let policy_hash = UInt160::from_bytes(&[0x77; 20]).unwrap();
    let target_hash = UInt160::from_bytes(&[0x88; 20]).unwrap();
    let whitelisted = Arc::new(AtomicBool::new(true));

    let mut registry = NativeRegistry::empty();
    registry.register(Arc::new(TogglePolicyNative {
        hash: policy_hash,
        whitelisted: Arc::clone(&whitelisted),
        methods: Vec::new(),
    }));

    let mut settings = ProtocolSettings::default();
    // Keep current_index at 0 while persisting index is 1 where HfFaun activates.
    settings.hardforks.insert(Hardfork::HfFaun, 1);
    settings.hardforks.insert(Hardfork::HfHuyao, 100);

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let engine_services = EngineNativeServices {
        registry,
        state_reader: Arc::new(WhitelistReader { whitelisted }),
        witness_hash_resolver: Arc::new(DummyResolver),
        policy_hash,
        default_exec_fee_factor: 30,
        default_storage_price: 100_000,
    };

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        settings,
        TEST_MODE_GAS,
        None,
        engine_services,
    )
    .expect("engine");

    assert_eq!(engine.current_block_index(), 0);
    assert_eq!(engine.persisting_index(), 1);
    assert_eq!(
        engine
            .whitelisted_native_fee(target_hash, "transfer", 4)
            .expect("whitelist removed in v3.11.6"),
        None
    );
}

#[test]
fn large_gas_limit_does_not_saturate_internal_fee_amount() {
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfFaun, 0);
    let gas_limit = 5_000_000_000_000_000i64; // > i64::MAX / 10_000
    let engine_services = EngineNativeServices {
        registry: NativeRegistry::empty(),
        state_reader: Arc::new(WhitelistReader {
            whitelisted: Arc::new(AtomicBool::new(false)),
        }),
        witness_hash_resolver: Arc::new(DummyResolver),
        policy_hash: UInt160::zero(),
        default_exec_fee_factor: 30,
        default_storage_price: 100_000,
    };
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings,
        gas_limit,
        None,
        engine_services,
    )
    .expect("engine");
    assert_eq!(engine.gas_left(), gas_limit);
    engine.add_fee_datoshi(123_456).expect("charge fee");
    assert_eq!(engine.fee_consumed(), 123_456);
    assert_eq!(engine.gas_left(), gas_limit - 123_456);
}

#[test]
fn runtime_current_signers_without_container_charges_huyao_null_ref_fee() {
    let mut settings = ProtocolSettings::testnet();
    // persisting_index is 1 (WhitelistReader::current_index() == 0), so activating Huyao at
    // height 1 keeps resolution config-based at height 1 and enables Huyao immediately.
    settings.hardforks.insert(Hardfork::HfHuyao, 1);
    let make_services = || EngineNativeServices {
        registry: NativeRegistry::empty(),
        state_reader: Arc::new(WhitelistReader {
            whitelisted: Arc::new(AtomicBool::new(false)),
        }),
        witness_hash_resolver: Arc::new(DummyResolver),
        policy_hash: UInt160::zero(),
        default_exec_fee_factor: 30,
        default_storage_price: 100_000,
    };
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings.clone(),
        TEST_MODE_GAS,
        None,
        make_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![neo_vm::OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("load script");
    let exec_fee_factor = i64::from(engine.exec_fee_factor_raw());
    let before = engine.fee_consumed;
    engine
        .runtime_current_signers()
        .expect("current signers without container");
    let expected_huyao =
        i128::from(op_code_prices_v1::CURRENT_SIGNERS_PRICE_PER_REF) * i128::from(exec_fee_factor);
    assert_eq!(engine.fee_consumed - before, expected_huyao);

    // Pre-Huyao pushes Null with no ref fee.
    settings.hardforks.remove(&Hardfork::HfHuyao);
    let mut pre_huyao = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings,
        TEST_MODE_GAS,
        None,
        make_services(),
    )
    .expect("pre_huyao engine");
    pre_huyao
        .load_script(vec![neo_vm::OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("load script");
    let pre_before = pre_huyao.fee_consumed;
    pre_huyao
        .runtime_current_signers()
        .expect("pre_huyao current signers");
    assert_eq!(pre_huyao.fee_consumed - pre_before, 0);
}

#[test]
fn non_boundary_jump_targets_charge_huyao_opcode_gas() {
    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfHuyao, 1);

    // Non-strict script that parses cleanly from offset 0 (`JMP +4`, `PUSHDATA1 4 <payload>`),
    // while `JMP +4` lands at offset 4 inside `PUSHDATA1`'s payload (`PUSH1, PUSH1, ADD, RET`).
    let non_boundary_script = vec![0x22, 0x04, 0x0C, 0x04, 0x11, 0x11, 0x9E, 0x40];
    let boundary_script = vec![0x11, 0x11, 0x9E, 0x40];

    let run = |script: Vec<u8>| {
        let services = EngineNativeServices {
            registry: NativeRegistry::empty(),
            state_reader: Arc::new(WhitelistReader {
                whitelisted: Arc::new(AtomicBool::new(false)),
            }),
            witness_hash_resolver: Arc::new(DummyResolver),
            policy_hash: UInt160::zero(),
            default_exec_fee_factor: 30,
            default_storage_price: 100_000,
        };
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::new(PersistenceDataCache::new(false)),
            None,
            settings.clone(),
            TEST_MODE_GAS,
            None,
            services,
        )
        .expect("engine");
        engine
            .load_script(script, CallFlags::ALL, None)
            .expect("load script");
        assert_eq!(engine.execute_allow_fault(), neo_vm::VmState::HALT);
        assert_eq!(
            engine
                .result_stack()
                .peek(0)
                .expect("result")
                .as_int()
                .unwrap(),
            num_bigint::BigInt::from(2)
        );
        engine.fee_consumed
    };

    let jumped_fee = run(non_boundary_script);
    let linear_fee = run(boundary_script);
    assert!(
        jumped_fee > linear_fee,
        "jumping to non-boundary instructions under HF_Huyao must still charge JMP + body opcodes ({jumped_fee} vs {linear_fee})"
    );
}
