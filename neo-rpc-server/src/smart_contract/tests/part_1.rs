#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::rpc_error::RpcError;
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
async fn invokescript_returns_fault_state_in_result() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = vec![OpCode::ABORT.byte()];
    let params = [Value::String(Base64::encode(script))];
    let result = (invokescript.callback())(&server, &params).expect("invoke result");

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state field");
    assert_eq!(state, "FAULT");

    let exception = result
        .get("exception")
        .and_then(Value::as_str)
        .expect("exception field");
    assert!(
        exception.contains("ABORT"),
        "expected ABORT message, got {exception}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_returns_unknown_contract_for_missing_contract() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");

    let unknown = UInt160::zero().to_string();
    let params = [Value::String(unknown)];
    let err = (invokecontractverify.callback())(&server, &params).expect_err("should error");
    assert_eq!(err.code(), -102);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_rejects_invalid_hash() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");

    let params = [Value::String("invalid_script_hash".to_string())];
    let err = (invokecontractverify.callback())(&server, &params).expect_err("invalid hash");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_returns_true_for_deployed_contract() {
    let server = make_server(RpcServerConfig::default());
    let contract_hash = deploy_verify_contract(&server.system());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");

    let params = [Value::String(contract_hash.to_string())];
    let result = (invokecontractverify.callback())(&server, &params).expect("invoke verify");
    assert_eq!(result.get("state").and_then(Value::as_str), Some("HALT"));

    let stack = result
        .get("stack")
        .and_then(Value::as_array)
        .expect("stack");
    let first = stack.first().expect("stack item");
    assert_eq!(first.get("type").and_then(Value::as_str), Some("Boolean"));
    assert_eq!(first.get("value").and_then(Value::as_bool), Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_rejects_missing_verify_method() {
    let server = make_server(RpcServerConfig::default());
    let contract_hash = deploy_no_verify_contract(&server.system());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");

    let params = [Value::String(contract_hash.to_string()), json!([])];
    let err =
        (invokecontractverify.callback())(&server, &params).expect_err("missing verify method");
    assert_eq!(err.code(), -512);
    assert!(err.to_string().contains("haven't got verify method"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_total_supply_matches_csharp() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let neo_hash = NeoToken::new().hash().to_string();
    let params = [
        Value::String(neo_hash),
        Value::String("totalSupply".to_string()),
        Value::Array(Vec::new()),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke totalSupply");

    let script = result
        .get("script")
        .and_then(|value| value.as_str())
        .expect("script");
    assert_eq!(
        script,
        "wh8MC3RvdGFsU3VwcGx5DBT1Y+pAvCg9TQ4FxI6jBbPyoHNA70FifVtS"
    );

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(first.get("type").and_then(|v| v.as_str()), Some("Integer"));
    assert_eq!(
        first.get("value").and_then(|v| v.as_str()),
        Some("100000000")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_symbol_returns_byte_string() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let neo_hash = NeoToken::new().hash().to_string();
    let params = [
        Value::String(neo_hash),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke symbol");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(
        first.get("type").and_then(|v| v.as_str()),
        Some("ByteString")
    );
    assert_eq!(first.get("value").and_then(|v| v.as_str()), Some("TkVP"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_cryptolib_sha256_with_argument_halts() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let crypto_hash = CryptoLib::new().hash().to_string();
    let params = [
        Value::String(crypto_hash),
        Value::String("sha256".to_string()),
        json!([{"type": "ByteArray", "value": "aGVsbG8="}]),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke cryptolib sha256");

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(
        first.get("type").and_then(|v| v.as_str()),
        Some("ByteString")
    );
    let value = first
        .get("value")
        .and_then(|v| v.as_str())
        .expect("byte string value");
    assert_eq!(value, "LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=");
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_passes_hash160_in_display_form_to_the_contract() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    // The stored entry is contract id + account prefix + address bytes, holding
    // the serialized account state the native contract writes.
    let account = UInt160::parse("0x0bf916d727c75f2e51e1ab2c476304513da59701").expect("address");
    let mut store = server.system().context().store_snapshot_cache();
    let key = StorageKey::create_with_uint160(
        NeoToken::new().id(),
        neo_execution::native::fungible_token::PREFIX_ACCOUNT,
        &account,
    );
    let state = neo_vm::StackValue::Struct(vec![
        neo_vm::StackValue::BigInteger(BigInt::from(3_000_000).to_signed_bytes_le()),
        neo_vm::StackValue::Integer(0),
        neo_vm::StackValue::Null,
        neo_vm::StackValue::BigInteger(Vec::new()),
    ]);
    let bytes = BinarySerializer::serialize_stack_value(&state, &ExecutionEngineLimits::default())
        .expect("account state");
    store.add(key, StorageItem::from_bytes(bytes));
    store.commit();

    let neo_hash = NeoToken::new().hash().to_string();
    let balance_of = |argument: &str| {
        let params = [
            Value::String(neo_hash.clone()),
            Value::String("balanceOf".to_string()),
            json!([{"type": "Hash160", "value": argument}]),
        ];
        let result = (invokefunction.callback())(&server, &params).expect("invoke balanceOf");
        assert_eq!(result["state"], "HALT");
        result["stack"][0]["value"]
            .as_str()
            .expect("balance")
            .to_string()
    };
    assert_eq!(
        balance_of("0x0bf916d727c75f2e51e1ab2c476304513da59701"),
        "3000000"
    );
    // Supplying the little-endian key bytes as text addresses a different
    // account: the text is always read as the big-endian display form.
    let key_bytes = account
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(balance_of(&key_bytes), "0");

    let params = [
        Value::String(neo_hash),
        Value::String("balanceOf".to_string()),
        json!([{"type": "Hash160", "value": "0x0bf9"}]),
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("short hash");
    assert_invalid_params_data(&err, "Invalid Hash160, expected 0x-prefixed hex string");
}

#[test]
fn invoke_arguments_keep_the_integer_width() {
    // C# EmitPush(BigInteger) rounds the width up to PUSHINT8..256.
    let wide = BigInt::from(2).pow(70);
    let parameter = neo_execution::ContractParameter::integer(wide);
    let script = super::super::helpers::build_dynamic_call_script(
        UInt160::zero(),
        "op",
        std::slice::from_ref(&parameter),
    )
    .expect("script");
    let mut expected_operand = vec![0u8; 8];
    expected_operand.push(0x40);
    expected_operand.extend_from_slice(&[0u8; 7]);
    let mut expected = vec![OpCode::PUSHINT128.byte()];
    expected.extend_from_slice(&expected_operand);
    assert!(
        script.starts_with(&expected),
        "script {script:02x?} must open with PUSHINT128 {expected_operand:02x?}"
    );

    let oversized = neo_execution::ContractParameter::integer(BigInt::from(2).pow(255));
    let err = super::super::helpers::build_dynamic_call_script(
        UInt160::zero(),
        "op",
        std::slice::from_ref(&oversized),
    )
    .expect_err("wider than PUSHINT256");
    assert_eq!(err.code(), -32603);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_total_supply_matches_csharp() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = "wh8MC3RvdGFsU3VwcGx5DBT1Y+pAvCg9TQ4FxI6jBbPyoHNA70FifVtS";
    let params = [Value::String(script.to_string())];
    let result = (invokescript.callback())(&server, &params).expect("invoke script");

    let echoed = result
        .get("script")
        .and_then(|value| value.as_str())
        .expect("script");
    assert_eq!(echoed, script);

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(first.get("type").and_then(|v| v.as_str()), Some("Integer"));
    assert_eq!(
        first.get("value").and_then(|v| v.as_str()),
        Some("100000000")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_push1_reports_csharp_gas_units() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let params = [Value::String("EQ==".to_string())];
    let result = (invokescript.callback())(&server, &params).expect("invoke push1 script");

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let gas = result
        .get("gasconsumed")
        .and_then(|value| value.as_str())
        .expect("gasconsumed");
    // v3.11.2: ProtocolSettings.Default back-fills every config-managed hardfork
    // (through HF_Huyao) to height 0, so dynamic pricing is active at genesis.
    // PUSH1 uses StaticCoefficients[PUSH1] = 2187 (1e-11 GAS) instead of the
    // legacy OpCodePriceTable value, and FeeConsumed divides by the full factor:
    // DivideCeiling(30 * 10000 * 2187 / 10^7) = 66 datoshi (matches C#).
    assert_eq!(gas, "66");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(first.get("type").and_then(|v| v.as_str()), Some("Integer"));
    assert_eq!(first.get("value").and_then(|v| v.as_str()), Some("1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_transfer_returns_false() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = "CxEMFPlu76Cuc+bgteStE4ozsOWTNUdrDBQtYNweHko3YcnMFOes3ceblcI/lRTAHwwIdHJhbnNmZXIMFPVj6kC8KD1NDgXEjqMFs/Kgc0DvQWJ9W1I=";
    let params = [Value::String(script.to_string())];
    let result = (invokescript.callback())(&server, &params).expect("invoke transfer script");

    let state = result
        .get("state")
        .and_then(|value| value.as_str())
        .expect("state");
    assert_eq!(state, "HALT");

    let stack = result
        .get("stack")
        .and_then(|value| value.as_array())
        .expect("stack");
    let first = stack.first().expect("stack entry");
    assert_eq!(first.get("type").and_then(|v| v.as_str()), Some("Boolean"));
    assert_eq!(
        first.get("value").and_then(serde_json::Value::as_bool),
        Some(false)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_with_diagnostics_denied_by_default() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = "wh8MC3RvdGFsU3VwcGx5DBT1Y+pAvCg9TQ4FxI6jBbPyoHNA70FifVtS";
    let params = [
        Value::String(script.to_string()),
        Value::Array(Vec::new()),
        Value::Bool(true),
    ];
    let err = (invokescript.callback())(&server, &params)
        .expect_err("diagnostics must be denied when AllowDiagnostic is false");
    assert_eq!(
        err.code(),
        crate::rpc_error::RpcError::access_denied().code()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn diagnostic_endpoints_fail_closed_when_allow_diagnostic_is_disabled() {
    let server = make_server(RpcServerConfig::default());
    assert!(!server.settings().allow_diagnostic);
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");
    let invokescript = find_handler(&handlers, "invokescript");
    let debug_trace_script = find_handler(&handlers, "experimental_debugtracescript");
    let agent_sim = find_handler(&handlers, "experimental_agentsimulatetransaction");

    let script = "wh8MC3RvdGFsU3VwcGx5DBT1Y+pAvCg9TQ4FxI6jBbPyoHNA70FifVtS";
    let neo_hash = NeoToken::new().hash().to_string();

    let err = (invokescript.callback())(
        &server,
        &[
            Value::String(script.to_string()),
            Value::Array(Vec::new()),
            Value::Bool(true),
        ],
    )
    .expect_err("invokescript with useDiagnostic=true must be denied by default");
    assert_eq!(err.code(), RpcError::access_denied().code());

    let err = (invokefunction.callback())(
        &server,
        &[
            Value::String(neo_hash),
            Value::String("totalSupply".to_string()),
            Value::Array(Vec::new()),
            Value::Array(Vec::new()),
            Value::Bool(true),
        ],
    )
    .expect_err("invokefunction with useDiagnostic=true must be denied by default");
    assert_eq!(err.code(), RpcError::access_denied().code());

    let err = (debug_trace_script.callback())(&server, &[Value::String(script.to_string())])
        .expect_err("experimental_debugtracescript must be denied by default");
    assert_eq!(err.code(), RpcError::access_denied().code());

    let err = (agent_sim.callback())(&server, &[Value::String(script.to_string())])
        .expect_err("experimental_agentsimulatetransaction must be denied by default");
    assert_eq!(err.code(), RpcError::access_denied().code());

    // Normal invokescript without diagnostics still succeeds when allow_diagnostic is false.
    let ok = (invokescript.callback())(&server, &[Value::String(script.to_string())])
        .expect("invokescript without diagnostics succeeds");
    assert_eq!(ok.get("state").and_then(Value::as_str), Some("HALT"));
    assert!(ok.get("diagnostics").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_preserves_explicit_empty_signers() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let mut sb = neo_vm::ScriptBuilder::new();
    sb.emit_syscall("System.Runtime.CurrentSigners").unwrap();
    let script_b64 = Base64::encode(sb.to_array());

    // Omitted signers -> default [UInt160::zero()].
    let default_res =
        (invokescript.callback())(&server, &[Value::String(script_b64.clone())]).unwrap();
    assert_eq!(default_res["state"], "HALT");
    assert_eq!(
        default_res["stack"][0]["value"].as_array().unwrap().len(),
        1
    );

    // Explicit empty signers -> preserved as [] (matches C# v3.11.6).
    let empty_res = (invokescript.callback())(
        &server,
        &[Value::String(script_b64), Value::Array(Vec::new())],
    )
    .unwrap();
    assert_eq!(empty_res["state"], "HALT");
    assert_eq!(empty_res["stack"][0]["value"].as_array().unwrap().len(), 0);

    // GetScriptContainer with explicit empty signers faults on missing sender.
    let mut sb2 = neo_vm::ScriptBuilder::new();
    sb2.emit_syscall("System.Runtime.GetScriptContainer")
        .unwrap();
    let container_b64 = Base64::encode(sb2.to_array());
    let fault_res = (invokescript.callback())(
        &server,
        &[Value::String(container_b64), Value::Array(Vec::new())],
    )
    .unwrap();
    assert_eq!(fault_res["state"], "FAULT");
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_with_diagnostics_includes_invoked_contract() {
    let server = make_server(RpcServerConfig {
        allow_diagnostic: true,
        ..Default::default()
    });
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let script = "wh8MC3RvdGFsU3VwcGx5DBT1Y+pAvCg9TQ4FxI6jBbPyoHNA70FifVtS";
    let params = [
        Value::String(script.to_string()),
        Value::Array(Vec::new()),
        Value::Bool(true),
    ];
    let result = (invokescript.callback())(&server, &params).expect("invoke script");

    let diagnostics = result
        .get("diagnostics")
        .and_then(Value::as_object)
        .expect("diagnostics");
    let invoked = diagnostics
        .get("invokedcontracts")
        .expect("invokedcontracts");

    fn collect_hashes(node: &Value, output: &mut Vec<String>) {
        let Some(obj) = node.as_object() else {
            return;
        };
        if let Some(hash) = obj.get("hash").and_then(Value::as_str) {
            output.push(hash.to_string());
        }
        if let Some(children) = obj.get("call").and_then(Value::as_array) {
            for child in children {
                collect_hashes(child, output);
            }
        }
    }

    let mut hashes = Vec::new();
    collect_hashes(invoked, &mut hashes);
    assert!(hashes.contains(&NeoToken::new().hash().to_string()));

    // C# parity (RpcServer.GetInvokeResult in neo-modules): "storagechanges"
    // serializes session.Engine.Snapshot.GetChangeSet() - the uncommitted
    // change set of the engine's cloned snapshot. The script below is a pure
    // read (NEO.totalSupply) against a snapshot that already contains the
    // persisted genesis state, so no storage writes occur and the change set
    // is empty - exactly as in C#.
    let storage_changes = diagnostics
        .get("storagechanges")
        .and_then(Value::as_array)
        .expect("storagechanges");
    assert!(storage_changes.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_with_diagnostics_caps_call_loop_without_overflow() {
    let server = make_server(RpcServerConfig {
        allow_diagnostic: true,
        ..Default::default()
    });
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    // `NAQi/kA=` = `[0x34, 0x04, 0x22, 0xfe, 0x40]` (`CALL +4; JMP -2; RET`):
    // loops CALL/RET until GAS exhaustion, generating >16,384 invocations.
    let params = [
        Value::String("NAQi/kA=".to_string()),
        Value::Array(Vec::new()),
        Value::Bool(true),
    ];
    let result = (invokescript.callback())(&server, &params).expect("invoke script");
    let diagnostics = result
        .get("diagnostics")
        .and_then(Value::as_object)
        .expect("diagnostics");
    let invoked = diagnostics
        .get("invokedcontracts")
        .and_then(Value::as_object)
        .expect("invokedcontracts object");

    assert_eq!(invoked.get("truncated"), Some(&Value::Bool(true)));

    fn count_nodes_iter(root: &serde_json::Map<String, Value>) -> usize {
        let mut stack = vec![root];
        let mut count = 0usize;
        while let Some(node) = stack.pop() {
            count += 1;
            if let Some(children) = node.get("call").and_then(Value::as_array) {
                for child in children {
                    if let Some(obj) = child.as_object() {
                        stack.push(obj);
                    }
                }
            }
        }
        count
    }

    assert!(count_nodes_iter(invoked) <= crate::diagnostic::MAX_DIAGNOSTIC_NODES);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_rejects_invalid_base64() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    for (params, detail) in [
        (json!([]), "Required parameter 'script' is missing"),
        (json!([null]), "Required parameter 'script' is missing"),
        (
            json!(["not-base64"]),
            "Invalid Base64-encoded bytes: \"not-base64\"",
        ),
        (
            json!(["\u{a0}"]),
            "Invalid Base64-encoded bytes: \"\\u00A0\"",
        ),
        (json!([false]), "Invalid base64-encoded bytes: false"),
        (
            json!([{"nested":true}]),
            r#"Invalid base64-encoded bytes: {"nested":true}"#,
        ),
        (json!(["?".repeat(16_384)]), "Invalid Base64-encoded bytes"),
    ] {
        let err = (invokescript.callback())(&server, params.as_array().unwrap()).unwrap_err();
        assert_eq!(err.code(), -32602);
        assert_eq!(err.data(), Some(detail));
    }
    let run = |script| (invokescript.callback())(&server, &[json!(script)]).unwrap();
    assert_eq!(run("EQ=="), run("E R\t==\r\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_faults_when_gas_limit_exceeded() {
    let config = RpcServerConfig {
        max_gas_invoke: 1_000_000,
        ..Default::default()
    };
    let max_gas = config.max_gas_invoke;
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let mut builder = ScriptBuilder::new();
    builder.emit_jump(OpCode::JMP_L, 0).expect("jump loop");
    let script = builder.to_array();

    let params = [Value::String(Base64::encode(script))];
    let result = (invokescript.callback())(&server, &params).expect("invoke loop");

    let state = result.get("state").and_then(Value::as_str).expect("state");
    assert_eq!(state, "FAULT");

    let exception = result
        .get("exception")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        exception.to_ascii_lowercase().contains("insufficient gas"),
        "expected insufficient gas error, got: {exception}"
    );

    let gas_consumed = result
        .get("gasconsumed")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<i64>().ok())
        .expect("gasconsumed");
    assert!(gas_consumed >= max_gas);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_script_hash() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let params = [
        Value::String("0x1234".to_string()),
        Value::String("symbol".to_string()),
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid hash");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_string_params_with_stable_messages() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let err = (invokefunction.callback())(&server, &[]).expect_err("missing script hash");
    assert_invalid_params_data(&err, "invokefunction expects string parameter 1");

    let params = [
        Value::String(UInt160::zero().to_string()),
        Value::Number(serde_json::Number::from(1)),
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("operation type");
    assert_invalid_params_data(&err, "invokefunction expects string parameter 2");
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_signer_scope() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let signers = json!([{
        "signer": {
            "account": UInt160::zero().to_string(),
            "scopes": "InvalidScopeValue"
        }
    }]);
    let params = [
        Value::String(UInt160::zero().to_string()),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid scopes");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_signer_account() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let signers = json!([{
        "signer": {
            "account": "NotAValidHash160",
            "scopes": "CalledByEntry"
        }
    }]);
    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid account");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_witness_invocation() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let signers = json!([{
        "signer": {
            "account": UInt160::zero().to_string(),
            "scopes": "CalledByEntry"
        },
        "witness": {
            "invocation": "!@#$",
            "verification": Base64::encode([0x01])
        }
    }]);
    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid invocation");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_witness_verification() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let signers = json!([{
        "signer": {
            "account": UInt160::zero().to_string(),
            "scopes": "CalledByEntry"
        },
        "witness": {
            "invocation": Base64::encode([0x01]),
            "verification": "!@#$"
        }
    }]);
    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("symbol".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid verification");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_rejects_invalid_contract_parameter() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let params = [
        Value::String(UInt160::zero().to_string()),
        Value::String("transfer".to_string()),
        json!([
            {"type": "Integer", "value": "NotAnInteger"}
        ]),
    ];
    let err = (invokefunction.callback())(&server, &params).expect_err("invalid parameter");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_returns_fault_state_for_missing_method() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("nonExistentMethod".to_string()),
        Value::Array(Vec::new()),
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke result");

    let state = result.get("state").and_then(Value::as_str).expect("state");
    assert_eq!(state, "FAULT");

    let exception = result
        .get("exception")
        .and_then(Value::as_str)
        .expect("exception");
    assert!(exception.contains("doesn't exist"));
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_sessions_disabled() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    // R70b: C# binds required parameters before checking SessionEnabled.
    let missing_err = (traverse.callback())(&server, &[]).expect_err("missing params");
    assert_eq!(missing_err.code(), -32602);

    let params = [
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(1)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("sessions disabled");
    assert_eq!(err.code(), -601);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminate_session_rejects_sessions_disabled() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let terminate = find_handler(&handlers, "terminatesession");

    // R70b: C# binds required sessionId before checking SessionEnabled.
    let missing_err = (terminate.callback())(&server, &[]).expect_err("missing sessionId");
    assert_eq!(missing_err.code(), -32602);

    let params = [Value::String(uuid::Uuid::new_v4().to_string())];
    let err = (terminate.callback())(&server, &params).expect_err("sessions disabled");
    assert_eq!(err.code(), -601);
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_unknown_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    let params = [
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(1)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("unknown session");
    assert_eq!(err.code(), -107);
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_expired_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        session_expiration_time: 0,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    let session = Session::new(
        server.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");
    let session_id = server.store_session(session).expect("store session");

    let params = [
        Value::String(session_id.to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(1)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("expired session");
    assert_eq!(err.code(), -107);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminate_session_rejects_unknown_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let terminate = find_handler(&handlers, "terminatesession");

    let params = [Value::String(uuid::Uuid::new_v4().to_string())];
    let result = (terminate.callback())(&server, &params).expect("unknown session returns false");
    assert_eq!(result, Value::Bool(false));
}
