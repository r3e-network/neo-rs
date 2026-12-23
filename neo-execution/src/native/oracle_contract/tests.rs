use super::*;
use crate::native::NativeContract;
use neo_primitives::CallFlags;
use neo_primitives::ContractParameterType;
use neo_primitives::TriggerType;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use std::sync::Arc;

fn application_engine(snapshot: Arc<PersistenceDataCache>) -> ApplicationEngine {
    ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default_settings(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("application engine")
}

#[test]
fn native_methods_match_oracle_protocol_metadata() {
    let oracle = OracleContract::new();
    let methods = oracle.methods();

    assert_eq!(methods.len(), 5);

    let request = &methods[0];
    assert_eq!(request.name, "request");
    assert_eq!(request.cpu_fee, 0);
    assert_eq!(request.storage_fee, 0);
    assert!(!request.safe);
    assert_eq!(
        request.required_call_flags,
        (CallFlags::STATES | CallFlags::ALLOW_NOTIFY).bits()
    );
    assert_eq!(
        request.parameters,
        vec![
            ContractParameterType::String,
            ContractParameterType::String,
            ContractParameterType::String,
            ContractParameterType::Any,
            ContractParameterType::Integer,
        ]
    );
    assert_eq!(
        request.parameter_names,
        vec!["url", "filter", "callback", "userData", "gasForResponse"]
    );
    assert_eq!(request.return_type, ContractParameterType::Void);

    let get_price = &methods[1];
    assert_eq!(get_price.name, "getPrice");
    assert_eq!(get_price.cpu_fee, 1 << 15);
    assert!(get_price.safe);
    assert_eq!(get_price.required_call_flags, CallFlags::READ_STATES.bits());
    assert!(get_price.parameters.is_empty());
    assert_eq!(get_price.return_type, ContractParameterType::Integer);

    let set_price = &methods[2];
    assert_eq!(set_price.name, "setPrice");
    assert_eq!(set_price.cpu_fee, 1 << 15);
    assert!(!set_price.safe);
    assert_eq!(set_price.required_call_flags, CallFlags::STATES.bits());
    assert_eq!(set_price.parameters, vec![ContractParameterType::Integer]);
    assert_eq!(set_price.parameter_names, vec!["price"]);
    assert_eq!(set_price.return_type, ContractParameterType::Void);

    let finish = &methods[3];
    assert_eq!(finish.name, "finish");
    assert_eq!(finish.cpu_fee, 0);
    assert!(!finish.safe);
    assert_eq!(
        finish.required_call_flags,
        (CallFlags::STATES | CallFlags::ALLOW_CALL | CallFlags::ALLOW_NOTIFY).bits()
    );
    assert!(finish.parameters.is_empty());
    assert_eq!(finish.return_type, ContractParameterType::Void);

    let verify = &methods[4];
    assert_eq!(verify.name, "verify");
    assert_eq!(verify.cpu_fee, 1 << 15);
    assert!(verify.safe);
    assert_eq!(verify.required_call_flags, 0);
    assert!(verify.parameters.is_empty());
    assert_eq!(verify.return_type, ContractParameterType::Boolean);

    assert!(methods.iter().all(|method| method.active_in.is_none()));
    assert!(methods.iter().all(|method| method.deprecated_in.is_none()));
}

/// Builds a PostPersist engine that observes `block` for the given height.
fn post_persist_engine(
    snapshot: Arc<PersistenceDataCache>,
    header_index: u32,
    transactions: Vec<neo_protocol::payloads::Transaction>,
) -> ApplicationEngine {
    let mut header = neo_protocol::payloads::Header::new();
    header.set_index(header_index);
    header.set_prev_hash(UInt256::zero());
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(u64::from(header_index) + 1);
    header.witness = neo_protocol::witness::Witness::new();
    let block = neo_protocol::payloads::Block {
        header,
        transactions,
    };
    ApplicationEngine::new(
        TriggerType::PostPersist,
        None,
        snapshot,
        Some(block),
        ProtocolSettings::testnet(),
        i64::MAX,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("post-persist engine")
}

/// Tracked storage effects, sorted by key for stable comparison.
fn storage_fingerprint(
    snapshot: &PersistenceDataCache,
) -> Vec<(Vec<u8>, neo_storage::TrackState, Vec<u8>)> {
    let mut tracked: Vec<_> = snapshot
        .tracked_items()
        .into_iter()
        .map(|(key, trackable)| (key.to_array(), trackable.state, trackable.item.to_value()))
        .collect();
    tracked.sort_by(|left, right| left.0.cmp(&right.0));
    tracked
}

/// Seeds one pending request (plus its URL id-list entry) and returns the
/// storage hash H160 of the request URL.
fn seed_pending_request(
    oracle: &OracleContract,
    snapshot: &PersistenceDataCache,
    id: u64,
) -> [u8; 20] {
    let request = PendingRequest {
        id,
        original_tx_id: UInt256::zero(),
        gas_for_response: 0,
        url: "http://localhost:10332/".to_string(),
        filter: None,
        callback_contract: UInt160::zero(),
        callback_method: "callback".to_string(),
        user_data: Vec::new(),
    };
    oracle
        .write_request(snapshot, &request)
        .expect("write pending request");
    let url_hash = oracle.compute_url_hash(&request.url);
    oracle
        .append_request_id(snapshot, &url_hash, id)
        .expect("append request id");
    url_hash
}

fn oracle_response_transaction(id: u64) -> neo_protocol::payloads::Transaction {
    let mut transaction = neo_protocol::payloads::Transaction::new();
    transaction.set_nonce(3);
    transaction.set_system_fee(1_000_000);
    transaction.set_valid_until_block(100);
    transaction.add_attribute(
        neo_protocol::payloads::TransactionAttribute::OracleResponse(
            neo_protocol::payloads::OracleResponse::new(
                id,
                neo_protocol::payloads::OracleResponseCode::Success,
                vec![],
            ),
        ),
    );
    transaction.set_script(vec![]);
    transaction
}

// Differential guard for the Phase 4B cleanup fast path: an empty block has
// no OracleResponse attribute, so the pre-optimization body read nothing and
// deleted nothing. The early return must reproduce that exactly, and must not
// reward oracle nodes either.
#[test]
fn post_persist_on_an_empty_block_leaves_pending_requests_untouched() {
    let oracle = OracleContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let url_hash = seed_pending_request(&oracle, snapshot.as_ref(), 7);
    let before = storage_fingerprint(&snapshot);

    let mut engine = post_persist_engine(Arc::clone(&snapshot), 1, Vec::new());
    oracle.post_persist(&mut engine).expect("post persist");

    assert_eq!(
        before,
        storage_fingerprint(&snapshot),
        "an empty block must not mutate oracle storage"
    );
    assert!(
        engine.notifications().is_empty(),
        "an empty block must not mint oracle rewards"
    );
    assert!(
        oracle
            .read_request(snapshot.as_ref(), 7)
            .expect("read request")
            .is_some(),
        "pending request must survive an empty block"
    );
    assert_eq!(
        oracle
            .read_id_list(snapshot.as_ref(), &url_hash)
            .expect("id list"),
        vec![7],
        "pending id list must survive an empty block"
    );
}

// The same fast path must still clean up an answered request; ordering and
// the id-list maintenance are the consensus-visible part of this hook.
#[test]
fn post_persist_still_cleans_up_an_answered_request() {
    let oracle = OracleContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let url_hash = seed_pending_request(&oracle, snapshot.as_ref(), 7);
    let before = storage_fingerprint(&snapshot);

    let mut engine = post_persist_engine(
        Arc::clone(&snapshot),
        1,
        vec![oracle_response_transaction(7)],
    );
    oracle.post_persist(&mut engine).expect("post persist");

    assert!(
        oracle
            .read_request(snapshot.as_ref(), 7)
            .expect("read request")
            .is_none(),
        "answered request must be deleted"
    );
    assert!(
        oracle
            .read_id_list(snapshot.as_ref(), &url_hash)
            .expect("id list")
            .is_empty(),
        "answered request must leave the pending id list"
    );
    assert!(
        before != storage_fingerprint(&snapshot),
        "cleaning up an answered request must mutate storage"
    );
}

// A response id without a stored request is the `read_request -> None` path;
// it must stay a no-op rather than an error.
#[test]
fn post_persist_ignores_unknown_response_ids() {
    let oracle = OracleContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let before = storage_fingerprint(&snapshot);

    let mut engine = post_persist_engine(
        Arc::clone(&snapshot),
        1,
        vec![oracle_response_transaction(9)],
    );
    oracle.post_persist(&mut engine).expect("post persist");

    assert_eq!(
        before,
        storage_fingerprint(&snapshot),
        "an unknown response id must not mutate oracle storage"
    );
}

#[test]
fn dispatch_method_covers_declared_metadata_names() {
    let oracle = OracleContract::new();
    let mut engine = application_engine(Arc::new(PersistenceDataCache::new(false)));
    let mut names = std::collections::BTreeSet::new();

    for method in oracle.methods() {
        if !names.insert(method.name.clone()) {
            continue;
        }

        if let Err(err) = oracle.dispatch_method(&mut engine, &method.name, &[]) {
            assert!(
                !err.to_string().contains("Unknown method:"),
                "declared method {} did not dispatch: {err}",
                method.name
            );
        }
    }

    let err = oracle
        .dispatch_method(&mut engine, "__missing__", &[])
        .expect_err("unknown method");
    assert!(
        err.to_string().contains("Unknown method: __missing__"),
        "unexpected error: {err}"
    );
}

#[test]
fn request_inside_oracle_response_inherits_original_tx_id() {
    let oracle = OracleContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let origin_tx_hash = UInt256::from([0x77; 32]);
    let seeded = PendingRequest {
        id: 7,
        original_tx_id: origin_tx_hash,
        gas_for_response: 100_000_000,
        url: "https://example.com/1".to_string(),
        filter: None,
        callback_contract: UInt160::from([0x22; 20]),
        callback_method: "cb".to_string(),
        user_data: Vec::new(),
    };
    oracle
        .write_request(snapshot.as_ref(), &seeded)
        .expect("seed");

    // Register a calling contract in ContractManagement so `is_contract` passes.
    let nef = crate::contract_state::NefFile::new(String::new(), vec![neo_vm::OpCode::RET.byte()]);
    let mut manifest = crate::manifest::ContractManifest::new("Caller".to_string());
    let cb2_method = crate::manifest::ContractMethodDescriptor::new(
        "cb2".to_string(),
        Vec::new(),
        neo_primitives::ContractParameterType::Void,
        0,
        false,
    )
    .expect("cb2 method");
    manifest.abi = crate::manifest::ContractAbi::new(vec![cb2_method], Vec::new());
    let caller_contract = crate::native::contract_management::ContractManagement::new();
    let mut tx = oracle_response_transaction(7);
    tx.set_signers(vec![neo_protocol::payloads::Signer::new(
        UInt160::zero(),
        neo_primitives::WitnessScope::NONE,
    )]);
    let tx_arc: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx.clone());
    let mut engine = ApplicationEngine::new(
        neo_primitives::TriggerType::Application,
        Some(tx_arc),
        Arc::clone(&snapshot),
        None,
        neo_protocol::ProtocolSettings::default(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("oracle engine");
    engine
        .load_script(
            vec![neo_vm::OpCode::RET.byte()],
            neo_primitives::CallFlags::ALL,
            None,
        )
        .expect("script");
    let deployed_bytes = engine
        .call_native_contract(
            caller_contract.hash(),
            "deploy",
            &[
                nef.to_bytes(),
                manifest.to_json().unwrap().to_string().into_bytes(),
                Vec::new(),
            ],
        )
        .expect("deploy caller");
    let val = neo_vm::BinarySerializer::deserialize_stack_value(&deployed_bytes).unwrap();
    let mut deployed = crate::ContractState::default();
    deployed.from_stack_value(val).unwrap();
    let deployed_arc = Arc::new(deployed);
    engine
        .load_script_with_state(vec![neo_vm::OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = neo_primitives::CallFlags::ALL;
            state.script_hash = Some(deployed_arc.hash);
            state.native_calling_script_hash = Some(deployed_arc.hash);
            state.contract = Some(Arc::clone(&deployed_arc));
        })
        .expect("load caller script");

    oracle
        .try_invoke_stack_items(
            &mut engine,
            "request",
            &[
                neo_vm::StackItem::from_byte_string(b"https://example.com/chained".as_slice()),
                neo_vm::StackItem::Null,
                neo_vm::StackItem::from_byte_string(b"cb2".as_slice()),
                neo_vm::StackItem::from_byte_string(Vec::new()),
                neo_vm::StackItem::from_i64(100_000_000),
            ],
            true,
        )
        .expect("request must dispatch via StackItem")
        .expect("chained request");

    let chained = oracle
        .read_request(engine.snapshot_cache().as_ref(), 0)
        .expect("read chained")
        .expect("chained request stored");
    assert_eq!(chained.original_tx_id, origin_tx_hash);
    assert_ne!(chained.original_tx_id, tx.hash());
}

#[test]
fn request_allows_empty_callback_method_and_charges_fee_before_contract_check() {
    use num_traits::ToPrimitive;
    let oracle = OracleContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = application_engine(Arc::clone(&snapshot));
    let gas_for_response = 10_000_000i64;
    let expected_fee =
        oracle.get_price_value(snapshot.as_ref()).to_i64().unwrap() + gas_for_response;
    let fee_before = engine.gas_consumed();
    let err = oracle
        .request(
            &mut engine,
            &[
                b"https://example.com/empty-cb".to_vec(),
                Vec::new(),
                Vec::new(), // empty callback
                Vec::new(),
                gas_for_response.to_le_bytes().to_vec(),
            ],
        )
        .expect_err("fails later when no calling contract is loaded");
    assert!(
        !err.to_string().contains("Callback"),
        "empty callback must pass callback length/prefix validation: {err}"
    );
    assert!(
        engine.gas_consumed().saturating_sub(fee_before) >= expected_fee,
        "oracle request must charge price + gasForResponse before calling-contract check"
    );
}

#[test]
fn finish_matches_v3_11_3_without_original_tx_or_blocked_signer_check() {
    use crate::genesis::create_genesis_block;
    use crate::native::{
        PolicyContract,
        ledger_contract::{LedgerContract, PersistedTransactionState},
    };
    use neo_primitives::WitnessScope;
    use neo_protocol::{
        Hardfork, HardforkManager,
        payloads::{
            Block, Header, OracleResponse as TxOracleResponse, OracleResponseCode, Signer,
            Transaction, TransactionAttribute, Witness,
        },
    };
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{OpCode, ScriptBuilder, VmState as VMState};

    let mut settings = ProtocolSettings::mainnet();
    for &hf in HardforkManager::all() {
        if hf.is_config_managed() {
            settings.hardforks.insert(hf, 0);
        }
    }

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = create_genesis_block(&settings);
    let mut on_persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis),
        settings.clone(),
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist");
    on_persist.native_on_persist().expect("native on persist");

    // Activate HF_Iara on-chain at height 2 (PREFIX_HARDFORK = 25).
    let mut hf_key = vec![25u8];
    hf_key.extend_from_slice(Hardfork::HfIara.raw_name().as_bytes());
    snapshot.add(
        StorageKey::new(PolicyContract::new().id(), hf_key),
        StorageItem::from_bytes(2u32.to_le_bytes().to_vec()),
    );

    let oracle = OracleContract::new();
    let blocked_signer = UInt160::from([0x91; 20]);
    let mut orig_tx = Transaction::new();
    orig_tx.set_signers(vec![Signer::new(blocked_signer, WitnessScope::NONE)]);
    orig_tx.set_witnesses(vec![Witness::empty()]);
    orig_tx.set_script(vec![OpCode::RET.byte()]);
    let orig_tx_hash = orig_tx.hash();

    let request = PendingRequest {
        id: 7,
        original_tx_id: orig_tx_hash,
        gas_for_response: 0,
        url: "https://example.com/blocked".to_string(),
        filter: None,
        callback_contract: UInt160::zero(),
        callback_method: "cb".to_string(),
        user_data: vec![0x00],
    };
    oracle
        .write_request(snapshot.as_ref(), &request)
        .expect("write request");

    let mut sb = ScriptBuilder::new();
    sb.emit_push_int(0);
    sb.emit_pack();
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_string("finish");
    sb.emit_push(&oracle.hash().to_bytes());
    sb.emit_syscall("System.Contract.Call").unwrap();
    sb.emit_opcode(OpCode::RET);
    let script = sb.to_array();

    let make_block = |index: u32| {
        let header = Header::from_parts(
            0,
            UInt256::zero(),
            UInt256::zero(),
            1_000 + u64::from(index) * 1_000,
            0,
            index,
            0,
            UInt160::zero(),
            Witness::empty(),
            None,
        );
        Block::from_parts(header, Vec::new())
    };

    let make_finish_engine = |block_index: u32| {
        let mut tx = Transaction::new();
        tx.set_nonce(9);
        tx.set_system_fee(1_000_000);
        tx.set_valid_until_block(100);
        tx.add_attribute(TransactionAttribute::OracleResponse(TxOracleResponse::new(
            7,
            OracleResponseCode::Success,
            vec![1],
        )));
        tx.set_script(script.clone());
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            Some(Arc::new(tx) as Arc<dyn neo_primitives::Verifiable>),
            Arc::clone(&snapshot),
            Some(make_block(block_index)),
            settings.clone(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("finish engine");
        engine
            .load_script(script.clone(), CallFlags::ALL, None)
            .expect("load script");
        engine
    };

    // Pre-HfIara (height 1): finish skips the original-tx lookup and proceeds
    // directly to callback contract lookup.
    let mut pre_iara_engine = make_finish_engine(1);
    assert_eq!(pre_iara_engine.execute_allow_fault(), VMState::FAULT);
    let pre_iara_fault = pre_iara_engine.fault_exception().unwrap_or_default();
    assert!(
        !pre_iara_fault.contains("Original Oracle request transaction not found"),
        "pre-HfIara finish must not enforce original-tx check: {pre_iara_fault}"
    );
    assert!(
        pre_iara_fault
            .contains("Contract not found: UInt160(0x0000000000000000000000000000000000000000)"),
        "expected pre-HfIara finish to reach callback lookup, got: {pre_iara_fault}"
    );

    // Neo v3.11.6 (`OracleContract.Finish`, PR #4863): at/after HfIara (height 2),
    // missing original request transaction faults before invoking callback.
    let mut missing_orig_engine = make_finish_engine(2);
    assert_eq!(missing_orig_engine.execute_allow_fault(), VMState::FAULT);
    let missing_fault = missing_orig_engine.fault_exception().unwrap_or_default();
    assert!(
        missing_fault.contains("Original Oracle request transaction not found"),
        "expected HfIara finish to fault when original tx is missing, got: {missing_fault}"
    );

    // Seed original tx with blocked signer -> faults at HfIara (height 2) before callback.
    let persisted_tx = PersistedTransactionState::new(&orig_tx, 1);
    let mut orig_block = make_block(1);
    orig_block.transactions.push(orig_tx);
    LedgerContract::new()
        .store_block_state(snapshot.as_ref(), &orig_block, &[persisted_tx])
        .expect("store original tx");
    let mut blocked_key = vec![15u8];
    blocked_key.extend_from_slice(&blocked_signer.to_bytes());
    snapshot.add(
        StorageKey::new(PolicyContract::new().id(), blocked_key),
        StorageItem::from_bytes(0u64.to_le_bytes().to_vec()),
    );

    let mut blocked_engine = make_finish_engine(2);
    assert_eq!(blocked_engine.execute_allow_fault(), VMState::FAULT);
    let blocked_fault = blocked_engine.fault_exception().unwrap_or_default();
    assert!(
        blocked_fault.contains("An original Oracle request signer is blocked"),
        "expected HfIara finish to fault when original signer is blocked, got: {blocked_fault}"
    );
}

#[test]
fn set_price_rejects_int64_overflow() {
    let settings = ProtocolSettings::default_settings();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = crate::genesis::create_genesis_block(&settings);
    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    let committee =
        crate::native::NativeHelpers::committee_address(&settings, Some(snapshot.as_ref()));

    let mut tx = neo_protocol::payloads::Transaction::new();
    tx.set_signers(vec![neo_protocol::payloads::Signer::new(
        committee,
        neo_primitives::WitnessScope::GLOBAL,
    )]);
    tx.set_witnesses(vec![neo_protocol::witness::Witness::empty()]);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        None,
        settings,
        400_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![neo_vm::OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("load script");

    let oracle = OracleContract::new();
    let overflow =
        (num_bigint::BigInt::from(i64::MAX) + num_bigint::BigInt::from(1u8)).to_signed_bytes_le();
    let err = oracle
        .set_price(&mut engine, &[overflow])
        .expect_err("price > i64::MAX must fail");
    assert!(err.to_string().contains("Int64"));

    let valid = num_bigint::BigInt::from(i64::MAX).to_signed_bytes_le();
    oracle
        .set_price(&mut engine, &[valid])
        .expect("i64::MAX must succeed");
}
