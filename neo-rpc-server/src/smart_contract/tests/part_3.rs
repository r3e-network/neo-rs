#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use crate::session::Session;
use crate::test_support::{find_handler, test_system};
use neo_cryptography::Base64;
use neo_execution::StorageItemExt;
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::contract::Contract;
use neo_execution::contract_state::{ContractState, NefFile};
use neo_execution::helper::Helper as ContractHelper;
use neo_execution::iterators::{IteratorInterop, StorageIterator};
use neo_execution::manifest::{
    ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
};
use neo_execution::native::{ContractManagement, CryptoLib, NativeContract, NeoToken};
use neo_primitives::{ContractParameterType, FindOptions, TriggerType, UInt160, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::witness::Witness;
use neo_storage::persistence::transaction::apply_tracked_items;
use neo_storage::{StorageItem, StorageKey};
use neo_system::NeoSystem;
use neo_vm::stack_item::InteropInterface as VmInteropInterface;
use neo_vm::{BinarySerializer, ExecutionEngineLimits, Interoperable, OpCode, ScriptBuilder};
use neo_wallets::helper::Helper as WalletHelper;
use neo_wallets::wallet::{Wallet, WalletError, WalletResult};
use neo_wallets::{KeyPair, StandardWalletAccount, WalletAccount};
use num_bigint::BigInt;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test(flavor = "multi_thread")]
async fn diagnostic_traces_capture_native_invocation_and_syscalls() {
    let server = make_server(RpcServerConfig {
        allow_diagnostic: true,
        ..Default::default()
    });
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");
    let invokescript = find_handler(&handlers, "invokescript");

    let neo_hash = NeoToken::new().hash();
    let params = [
        Value::String(neo_hash.to_string()),
        Value::String("totalSupply".to_string()),
        Value::Array(Vec::new()),
        Value::Array(Vec::new()),
        Value::Bool(true),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke native totalSupply");
    assert_eq!(result.get("state").and_then(Value::as_str), Some("HALT"));
    let diagnostics = result
        .get("diagnostics")
        .and_then(Value::as_object)
        .expect("diagnostics");
    let traces = diagnostics
        .get("traces")
        .and_then(Value::as_object)
        .expect("traces root object");
    assert_eq!(traces.get("type").and_then(Value::as_str), Some("root"));
    let calls = traces
        .get("calls")
        .and_then(Value::as_array)
        .expect("root calls");
    let first = calls[0].as_object().expect("invocation object");
    assert_eq!(
        first.get("type").and_then(Value::as_str),
        Some("invocation")
    );
    assert_eq!(
        first.get("hash").and_then(Value::as_str),
        Some(neo_hash.to_string().as_str())
    );
    assert_eq!(
        first.get("method").and_then(Value::as_str),
        Some("totalSupply")
    );
    assert_eq!(first.get("isNative").and_then(Value::as_bool), Some(true));
    assert_eq!(
        first
            .get("return")
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str),
        Some("Integer")
    );

    // Verify internal CALL + INITSLOT + System.Runtime.GetNetwork syscall trace.
    let mut sb = ScriptBuilder::new();
    sb.emit_push_int(7);
    sb.emit_raw(&[OpCode::CALL.byte(), 3]);
    sb.emit_opcode(OpCode::RET);
    // Subroutine at offset 4: INITSLOT 0,1 ; SYSCALL GetNetwork ; LDARG0 ; ADD ; RET
    sb.emit_raw(&[OpCode::INITSLOT.byte(), 0, 1]);
    sb.emit_syscall("System.Runtime.GetNetwork")
        .expect("syscall");
    sb.emit_opcode(OpCode::LDARG0);
    sb.emit_opcode(OpCode::ADD);
    sb.emit_opcode(OpCode::RET);

    let script_res = (invokescript.callback())(
        &server,
        &[
            Value::String(Base64::encode(sb.to_array())),
            Value::Array(Vec::new()),
            Value::Bool(true),
        ],
    )
    .expect("invoke script with internal call and syscall");
    assert_eq!(
        script_res.get("state").and_then(Value::as_str),
        Some("HALT")
    );
    let script_traces = script_res["diagnostics"]["traces"].as_object().unwrap();
    let call_node = script_traces["calls"][0].as_object().unwrap();
    assert_eq!(call_node["type"].as_str(), Some("call"));
    assert_eq!(call_node["args"][0]["type"].as_str(), Some("Integer"));
    assert_eq!(call_node["args"][0]["value"].as_str(), Some("7"));
    let syscall_node = call_node["calls"][0].as_object().unwrap();
    assert_eq!(syscall_node["type"].as_str(), Some("syscall"));
    assert_eq!(
        syscall_node["name"].as_str(),
        Some("System.Runtime.GetNetwork")
    );
    assert_eq!(syscall_node["result"]["type"].as_str(), Some("Integer"));
    assert_eq!(
        syscall_node["result"]["value"].as_str(),
        Some(server.system().settings().network.to_string().as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_reports_unserializable_notification_in_place() {
    let config = RpcServerConfig {
        max_gas_invoke: 200_000_000_000,
        ..Default::default()
    };
    let server = make_server(config);
    let system = server.system();
    let mut store_cache = system.context().store_snapshot_cache();
    let snapshot = Arc::new(store_cache.data_cache().clone());

    // Deploy a contract that emits 180 valid notifications of `[false; 480]`
    // (~963 bytes serialized per event < 1024 limit; ~15.4 KiB JSON each => ~2.77 MiB total),
    // overflowing the 2 MiB response budget on the trailing notification while keeping VM state HALT.
    let mut builder = ScriptBuilder::new();
    for _ in 0..480 {
        builder.emit_opcode(OpCode::PUSHF);
    }
    builder.emit_push_int(480);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(1);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(180);

    let loop_start = builder.len();
    builder.emit_opcode(OpCode::DUP);
    builder.emit_opcode(OpCode::PUSH0);
    let jmple_pos = builder.len();
    builder
        .emit_jump(OpCode::JMPLE, 0)
        .expect("jmple placeholder");

    builder.emit_opcode(OpCode::PUSH1);
    builder.emit_opcode(OpCode::SUB);
    builder.emit_opcode(OpCode::OVER);
    builder.emit_push_string("DagBomb");
    builder
        .emit_syscall("System.Runtime.Notify")
        .expect("notify");

    let jmp_back_pos = builder.len();
    let back_offset = (loop_start as isize - jmp_back_pos as isize) as i32;
    builder
        .emit_jump(OpCode::JMP, back_offset)
        .expect("jmp back");

    let after_loop = builder.len();
    let mut script = builder.to_array();
    script[jmple_pos + 1] = ((after_loop as isize - jmple_pos as isize) as i8) as u8;
    script.push(OpCode::DROP.byte());
    script.push(OpCode::DROP.byte());
    script.push(OpCode::PUSH16.byte());
    script.push(OpCode::RET.byte());
    let nef = NefFile::new("notify-error-test".to_string(), script);

    let run_method = ContractMethodDescriptor::new(
        "run".to_string(),
        Vec::<ContractParameterDefinition>::new(),
        ContractParameterType::Integer,
        0,
        false,
    )
    .expect("run method");
    let dag_event = neo_execution::manifest::ContractEventDescriptor::new(
        "DagBomb".to_string(),
        vec![
            ContractParameterDefinition::new("payload".to_string(), ContractParameterType::Any)
                .expect("payload param"),
        ],
    )
    .expect("dag event");
    let mut manifest = ContractManifest::new("NotifyErrorContract".to_string());
    manifest.abi = ContractAbi::new(vec![run_method], vec![dag_event]);
    let manifest_bytes =
        serde_json::to_vec(&manifest.to_json().expect("manifest json")).expect("manifest bytes");

    let key_pair = KeyPair::from_private_key(&[0x46u8; 32]).expect("keypair");
    let sender = key_pair.get_script_hash();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
    tx.add_witness(Witness::new());

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        None,
        system.settings().clone(),
        50_000_000_000,
        None,
        neo_execution::native::composition::default_native_services(),
    )
    .expect("engine");
    let contract_bytes = engine
        .call_native_contract(
            ContractManagement::new().hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");
    let item =
        BinarySerializer::deserialize(&contract_bytes, &ExecutionEngineLimits::default(), None)
            .expect("contract stack item");
    let mut contract = ContractState::default();
    let _ = contract.from_stack_item(item);
    apply_tracked_items(&mut store_cache, engine.snapshot_cache().tracked_items());
    store_cache.commit();

    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");
    let params = [
        Value::String(contract.hash.to_string()),
        Value::String("run".to_string()),
    ];
    let result = (invokefunction.callback())(&server, &params)
        .expect("invoke returns ok with error notification");
    assert_eq!(result["state"].as_str(), Some("HALT"));
    let notifications = result["notifications"].as_array().expect("notifications");
    assert!(
        notifications.len() >= 2,
        "expected prior notifications plus in-place error"
    );
    assert!(notifications.first().expect("first").is_object());
    let err_str = notifications
        .last()
        .expect("trailing notification")
        .as_str()
        .expect("unserializable notification replaced in place with error string");
    assert!(err_str.starts_with("error: "), "got: {err_str}");
}

#[tokio::test(flavor = "multi_thread")]
async fn invoke_contract_verify_matches_csharp_v3116_semantics() {
    use neo_primitives::CallFlags;
    use neo_primitives::codec::{BinaryWriter, Serializable};

    let mut settings = ProtocolSettings::mainnet();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).expect("mainnet test system");
    let sender = UInt160::from([0x11u8; 20]);

    let deploy = |store: &mut neo_storage::persistence::StoreCache,
                  id: i32,
                  name: &str,
                  script: Vec<u8>,
                  methods: Vec<ContractMethodDescriptor>|
     -> ContractState {
        let nef = NefFile::new("r102-test".to_string(), script);
        let hash = ContractHelper::get_contract_hash(&sender, nef.checksum, name);
        let mut manifest = ContractManifest::new(name.to_string());
        manifest.abi = ContractAbi::new(methods, Vec::new());
        let cs = ContractState::new(id, hash, nef, manifest);
        let mut w = BinaryWriter::new();
        cs.serialize(&mut w).expect("serialize contract");
        let mut key_hash = vec![8u8];
        key_hash.extend_from_slice(&cs.hash.to_bytes());
        store.add(
            StorageKey::new(ContractManagement::ID, key_hash),
            StorageItem::from_bytes(w.into_bytes()),
        );
        let mut key_id = vec![12u8];
        key_id.extend_from_slice(&cs.id.to_be_bytes());
        store.add(
            StorageKey::new(ContractManagement::ID, key_id),
            StorageItem::from_bytes(cs.hash.to_bytes()),
        );
        cs
    };

    let build_sha_loop = |iters: i64| -> Vec<u8> {
        let mut sb = ScriptBuilder::new();
        sb.emit_push_int(iters);
        let head = sb.len();
        sb.emit_opcode(OpCode::DEC);
        sb.emit_push(&[0u8; 32]);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(CallFlags::READ_ONLY.bits() as i64);
        sb.emit_push(b"sha256");
        sb.emit_push(&CryptoLib::new().hash().to_bytes());
        sb.emit_syscall("System.Contract.Call").expect("call");
        sb.emit_opcode(OpCode::DROP);
        sb.emit_opcode(OpCode::DUP);
        let offset = (head as isize - sb.len() as isize) as i32;
        sb.emit_opcode(OpCode::JMPIF_L);
        sb.emit_raw(&offset.to_le_bytes());
        sb.emit_opcode(OpCode::DROP);
        sb.emit_push_bool(true);
        sb.emit_opcode(OpCode::RET);
        sb.into_array()
    };

    let (no_verify, int_verify, nonce_verify, mid_gas, over_20_gas, big_stack, circ_stack) = {
        let mut store = system.store_cache();
        let no_verify = deploy(
            &mut store,
            301,
            "NoVerify",
            vec![OpCode::RET.byte()],
            vec![
                ContractMethodDescriptor::new(
                    "dummy".into(),
                    vec![],
                    ContractParameterType::Void,
                    0,
                    true,
                )
                .unwrap(),
            ],
        );
        let int_verify = deploy(
            &mut store,
            302,
            "IntVerify",
            vec![OpCode::PUSH1.byte(), OpCode::RET.byte()],
            vec![
                ContractMethodDescriptor::new(
                    "verify".into(),
                    vec![],
                    ContractParameterType::Integer,
                    0,
                    true,
                )
                .unwrap(),
            ],
        );
        let nonce_verify = {
            let mut sb = ScriptBuilder::new();
            sb.emit_push_int(7);
            sb.emit_opcode(OpCode::EQUAL);
            sb.emit_syscall("System.Runtime.GetScriptContainer")
                .unwrap();
            sb.emit_push_int(2);
            sb.emit_opcode(OpCode::PICKITEM);
            sb.emit_push_int(0);
            sb.emit_opcode(OpCode::EQUAL);
            sb.emit_opcode(OpCode::BOOLAND);
            sb.emit_opcode(OpCode::RET);
            deploy(
                &mut store,
                303,
                "NonceVerify",
                sb.into_array(),
                vec![
                    ContractMethodDescriptor::new(
                        "verify".into(),
                        vec![
                            ContractParameterDefinition::new(
                                "x".into(),
                                ContractParameterType::Integer,
                            )
                            .unwrap(),
                        ],
                        ContractParameterType::Boolean,
                        0,
                        true,
                    )
                    .unwrap(),
                ],
            )
        };
        let mid_gas = deploy(
            &mut store,
            304,
            "MidGas",
            build_sha_loop(20),
            vec![
                ContractMethodDescriptor::new(
                    "verify".into(),
                    vec![],
                    ContractParameterType::Boolean,
                    0,
                    true,
                )
                .unwrap(),
            ],
        );
        let over_20_gas = deploy(
            &mut store,
            305,
            "Over20Gas",
            build_sha_loop(1050),
            vec![
                ContractMethodDescriptor::new(
                    "verify".into(),
                    vec![],
                    ContractParameterType::Boolean,
                    0,
                    true,
                )
                .unwrap(),
            ],
        );
        let big_stack = {
            let mut sb = ScriptBuilder::new();
            sb.emit_push(&[0u8; 300]);
            sb.emit_opcode(OpCode::RET);
            deploy(
                &mut store,
                306,
                "BigStack",
                sb.into_array(),
                vec![
                    ContractMethodDescriptor::new(
                        "verify".into(),
                        vec![],
                        ContractParameterType::Boolean,
                        0,
                        true,
                    )
                    .unwrap(),
                ],
            )
        };
        let circ_stack = {
            let mut sb = ScriptBuilder::new();
            sb.emit_opcode(OpCode::NEWARRAY0);
            sb.emit_opcode(OpCode::DUP);
            sb.emit_opcode(OpCode::DUP);
            sb.emit_opcode(OpCode::APPEND);
            sb.emit_opcode(OpCode::RET);
            deploy(
                &mut store,
                307,
                "CircStack",
                sb.into_array(),
                vec![
                    ContractMethodDescriptor::new(
                        "verify".into(),
                        vec![],
                        ContractParameterType::Boolean,
                        0,
                        true,
                    )
                    .unwrap(),
                ],
            )
        };
        store.commit();
        (
            no_verify,
            int_verify,
            nonce_verify,
            mid_gas,
            over_20_gas,
            big_stack,
            circ_stack,
        )
    };

    let server = crate::rpc_server::RpcServer::new(
        Arc::clone(&system),
        RpcServerConfig {
            max_gas_invoke: 5_000_000,
            max_stack_size: 256,
            ..RpcServerConfig::default()
        },
    );
    let handlers = RpcServerSmartContract::register_handlers();
    let verify = find_handler(&handlers, "invokecontractverify");

    // Parameter binding matches C# ParameterConverter.ToUInt160 / ToContractParameters / ToSignersAndWitnesses.
    let err = (verify.callback())(&server, &[]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(
        err.data(),
        Some("Required parameter 'scriptHash' is missing")
    );

    let err = (verify.callback())(&server, &[json!(123)]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid UInt160: 123"));

    let err = (verify.callback())(&server, &[json!(no_verify.hash.to_string()), json!("bad")])
        .unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid Addresses: \"bad\""));

    let err = (verify.callback())(&server, &[json!(no_verify.hash.to_string()), json!([null])])
        .unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid ContractParameter at [0]"));

    let err = (verify.callback())(
        &server,
        &[json!(no_verify.hash.to_string()), json!([]), json!("bad")],
    )
    .unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid SignersAndWitnesses: \"bad\""));

    // InvalidContractVerification includes arity and boolean return check.
    let err = (verify.callback())(&server, &[json!(no_verify.hash.to_string())]).unwrap_err();
    assert_eq!(err.code(), -512);
    assert_eq!(
        err.data(),
        Some(
            format!(
                "The smart contract {} haven't got verify method with 0 input parameters.",
                no_verify.hash
            )
            .as_str()
        )
    );

    let err = (verify.callback())(&server, &[json!(int_verify.hash.to_string())]).unwrap_err();
    assert_eq!(err.code(), -512);
    assert_eq!(
        err.data(),
        Some("The verify method doesn't return boolean value.")
    );

    // Deterministic tx.Nonce == 0.
    let ok = (verify.callback())(
        &server,
        &[
            json!(nonce_verify.hash.to_string()),
            json!([{"type": "Integer", "value": "7"}]),
        ],
    )
    .expect("nonce verify");
    assert_eq!(ok["state"], "HALT");
    assert_eq!(ok["stack"], json!([{"type": "Boolean", "value": true}]));

    // Uses 20 GAS TestModeGas (succeeds above 0.05 GAS max_gas_invoke, faults above 20 GAS).
    let mid = (verify.callback())(&server, &[json!(mid_gas.hash.to_string())]).expect("mid gas");
    assert_eq!(mid["state"], "HALT");
    assert_eq!(mid["stack"], json!([{"type": "Boolean", "value": true}]));

    let over =
        (verify.callback())(&server, &[json!(over_20_gas.hash.to_string())]).expect("over 20 gas");
    assert_eq!(over["state"], "FAULT");
    assert_eq!(over["exception"], "Insufficient GAS.");

    // Stack item serialization errors match C# InvokeResultJsonSerializer.ToJsonArray.
    let big =
        (verify.callback())(&server, &[json!(big_stack.hash.to_string())]).expect("big stack");
    assert_eq!(big["state"], "HALT");
    assert_eq!(big["stack"], json!(["error: Max size reached."]));

    let circ =
        (verify.callback())(&server, &[json!(circ_stack.hash.to_string())]).expect("circ stack");
    assert_eq!(circ["state"], "HALT");
    assert_eq!(circ["stack"], json!(["error: Circular reference."]));
}
