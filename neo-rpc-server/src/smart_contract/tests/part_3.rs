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
    let config = RpcServerConfig {
        allow_diagnostic: true,
        ..Default::default()
    };
    let server = make_server(config);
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
