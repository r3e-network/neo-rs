use super::*;
use crate::client::contract_script::{
    build_dynamic_call_script, build_hash160_call_script, emit_contract_call, emit_json_argument,
};
use crate::client::test_helpers::{
    invoke_response_integer, localhost_binding_permitted, mock_block_count,
    mock_calculate_network_fee, mock_invokescript, mock_invokescript_any, rpc_response,
};
use base64::{Engine as _, engine::general_purpose};
use mockito::{Matcher, Server};
use neo_primitives::CallFlags;
use neo_primitives::UInt256;
use neo_protocol::ProtocolSettings;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use reqwest::Url;
use serde_json::{Map, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

fn load_rpc_case_result(name: &str) -> Option<Map<String, Value>> {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("..");
    path.push("neo_csharp");
    path.push("node");
    path.push("tests");
    path.push("Neo.Network.RPC.Tests");
    path.push("RpcTestCases.json");
    if !path.exists() {
        eprintln!(
            "SKIP: neo_csharp submodule not initialized ({})",
            path.display()
        );
        return None;
    }
    let payload = fs::read_to_string(&path).expect("read RpcTestCases.json");
    let token = neo_primitives::codec::json::parse_strict_str(&payload, 128)
        .expect("parse RpcTestCases.json");
    let cases = token
        .as_array()
        .expect("RpcTestCases.json should be an array");
    for entry in cases.iter() {
        let token = entry;
        let obj = token.as_object().expect("case object");
        let case_name = obj
            .get("Name")
            .and_then(neo_primitives::codec::json::as_csharp_string)
            .unwrap_or_default();
        if case_name.eq_ignore_ascii_case(name) {
            let response = obj
                .get("Response")
                .and_then(|value| value.as_object())
                .expect("case response");
            let result = response
                .get("result")
                .and_then(|value| value.as_object())
                .expect("case result");
            return Some(result.clone());
        }
    }
    eprintln!("SKIP: RpcTestCases.json missing case: {name}");
    None
}

/// Builds the expected NEP-17 `transfer` invocation independently of
/// `Nep17Api`, which the wallet API delegates to.
fn build_transfer_script(
    script_hash: &UInt160,
    from: &UInt160,
    to: &UInt160,
    amount: &BigInt,
    data: Option<serde_json::Value>,
    add_assert: bool,
) -> Vec<u8> {
    let mut sb = ScriptBuilder::new();

    if let Some(d) = data {
        emit_json_argument(&mut sb, &d).expect("emit argument");
    } else {
        sb.emit_opcode(OpCode::PUSHNULL);
    }
    sb.emit_push_bigint(amount.clone()).expect("amount");
    sb.emit_push(&to.to_array());
    sb.emit_push(&from.to_array());
    sb.emit_push_int(4);
    sb.emit_pack();
    sb.emit_push_int(CallFlags::ALL.bits() as i64);
    sb.emit_push(b"transfer");
    sb.emit_push(&script_hash.to_array());
    sb.emit_syscall("System.Contract.Call").expect("syscall");
    if add_assert {
        sb.emit_opcode(OpCode::ASSERT);
    }

    sb.to_array()
}

fn mock_sendrawtransaction(server: &mut Server, hash: UInt256) {
    let mut result = Map::new();
    result.insert("hash".to_string(), Value::String(hash.to_string()));
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(
            r#""method"\s*:\s*"sendrawtransaction""#.into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(rpc_response(Value::Object(result)))
        .expect(1)
        .create();
}

#[tokio::test]
async fn wallet_api_get_unclaimed_gas_uses_block_count() {
    if !localhost_binding_permitted() {
        return;
    }

    let account = UInt160::zero();
    let settings = ProtocolSettings::default_settings();
    let address = WalletHelper::to_address(&account, settings.address_version);
    let block_count = 100u32;

    let mut sb = ScriptBuilder::new();
    sb.emit_push_int(i64::from(block_count));
    sb.emit_push(&account.to_array());
    sb.emit_push_int(2);
    sb.emit_pack();
    emit_contract_call(&mut sb, &neo_hash(), "unclaimedGas", CallFlags::ALL).expect("script");
    let script = sb.to_array();
    let script_b64 = general_purpose::STANDARD.encode(&script);

    let mut server = Server::new_async().await;
    mock_block_count(&mut server, block_count);
    mock_invokescript(
        &mut server,
        &script_b64,
        &invoke_response_integer(110_000_000),
    );

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let balance = api
        .get_unclaimed_gas(&address)
        .await
        .expect("unclaimed gas");
    assert!((balance - 1.1).abs() < f64::EPSILON);
}

#[tokio::test]
async fn wallet_api_get_token_balance_reads_integer() {
    if !localhost_binding_permitted() {
        return;
    }

    let account = UInt160::zero();
    let settings = ProtocolSettings::default_settings();
    let address = WalletHelper::to_address(&account, settings.address_version);
    let token_hash = UInt160::from_bytes(&[0x11u8; 20]).expect("token hash");

    let script = build_hash160_call_script(&token_hash, "balanceOf", &account, CallFlags::ALL)
        .expect("script");
    let script_b64 = general_purpose::STANDARD.encode(&script);

    let mut server = Server::new_async().await;
    mock_invokescript(&mut server, &script_b64, &invoke_response_integer(42));

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let balance = api
        .get_token_balance(&token_hash.to_string(), &address)
        .await
        .expect("token balance");
    assert_eq!(balance, BigInt::from(42u64));
}

#[tokio::test]
async fn wallet_api_get_neo_and_gas_balances() {
    if !localhost_binding_permitted() {
        return;
    }

    let account = UInt160::from_bytes(&[0x22u8; 20]).expect("account hash");
    let settings = ProtocolSettings::default_settings();
    let address = WalletHelper::to_address(&account, settings.address_version);

    let neo_script = build_hash160_call_script(&neo_hash(), "balanceOf", &account, CallFlags::ALL)
        .expect("script");
    let gas_script = build_hash160_call_script(&gas_hash(), "balanceOf", &account, CallFlags::ALL)
        .expect("script");
    let neo_script_b64 = general_purpose::STANDARD.encode(neo_script);
    let gas_script_b64 = general_purpose::STANDARD.encode(gas_script);

    let mut server = Server::new_async().await;
    mock_invokescript(
        &mut server,
        &neo_script_b64,
        &invoke_response_integer(1_00000000),
    );
    mock_invokescript(
        &mut server,
        &gas_script_b64,
        &invoke_response_integer(2_50000000),
    );

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let neo_balance = api.get_neo_balance(&address).await.expect("neo balance");
    assert_eq!(neo_balance, 1_00000000u32);

    let gas_balance = api.get_gas_balance(&address).await.expect("gas balance");
    assert!((gas_balance - 2.5).abs() < f64::EPSILON);
}

#[tokio::test]
async fn wallet_api_get_account_state_combines_balances() {
    if !localhost_binding_permitted() {
        return;
    }

    let account = UInt160::from_bytes(&[0x33u8; 20]).expect("account hash");
    let settings = ProtocolSettings::default_settings();
    let address = WalletHelper::to_address(&account, settings.address_version);
    let block_count = 77u32;

    let neo_script = build_hash160_call_script(&neo_hash(), "balanceOf", &account, CallFlags::ALL)
        .expect("script");
    let gas_script = build_hash160_call_script(&gas_hash(), "balanceOf", &account, CallFlags::ALL)
        .expect("script");
    let mut unclaimed_sb = ScriptBuilder::new();
    unclaimed_sb.emit_push_int(i64::from(block_count));
    unclaimed_sb.emit_push(&account.to_array());
    unclaimed_sb.emit_push_int(2);
    unclaimed_sb.emit_pack();
    emit_contract_call(
        &mut unclaimed_sb,
        &neo_hash(),
        "unclaimedGas",
        CallFlags::ALL,
    )
    .expect("script");
    let unclaimed_script = unclaimed_sb.to_array();

    let neo_script_b64 = general_purpose::STANDARD.encode(neo_script);
    let gas_script_b64 = general_purpose::STANDARD.encode(gas_script);
    let unclaimed_script_b64 = general_purpose::STANDARD.encode(unclaimed_script);

    let mut server = Server::new_async().await;
    mock_invokescript(
        &mut server,
        &neo_script_b64,
        &invoke_response_integer(10_00000000),
    );
    mock_invokescript(
        &mut server,
        &gas_script_b64,
        &invoke_response_integer(2_10000000),
    );
    mock_block_count(&mut server, block_count);
    mock_invokescript(
        &mut server,
        &unclaimed_script_b64,
        &invoke_response_integer(50_000000),
    );

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let state = api
        .get_account_state(&address)
        .await
        .expect("account state");
    assert_eq!(state.address, address);
    assert_eq!(state.neo_balance, 10_00000000u32);
    assert!((state.gas_balance - 2.1).abs() < f64::EPSILON);
    assert!((state.unclaimed_gas - 0.5).abs() < f64::EPSILON);
}

#[tokio::test]
async fn wallet_api_claim_gas_sends_transaction_and_skips_assert() {
    if !localhost_binding_permitted() {
        return;
    }

    let settings = ProtocolSettings::default_settings();
    let key = KeyPair::from_wif("KyXwTh1hB76RRMquSvnxZrJzQx7h9nQP2PCRL38v6VDb5ip3nf1p")
        .expect("key pair");

    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 2);
    mock_calculate_network_fee(&mut server, 0);
    mock_invokescript_any(&mut server, &invoke_response_integer(1_00000000));
    mock_sendrawtransaction(&mut server, UInt256::zero());

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let tx = api
        .claim_gas_with_assert(&key, false)
        .await
        .expect("claim gas");
    assert_ne!(tx.script().last().copied(), Some(OpCode::ASSERT.byte()));
}

#[tokio::test]
async fn wallet_api_claim_gas_accepts_wif_string() {
    if !localhost_binding_permitted() {
        return;
    }

    let settings = ProtocolSettings::default_settings();
    let wif = "KyXwTh1hB76RRMquSvnxZrJzQx7h9nQP2PCRL38v6VDb5ip3nf1p";

    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 2);
    mock_calculate_network_fee(&mut server, 0);
    mock_invokescript_any(&mut server, &invoke_response_integer(1_00000000));
    mock_sendrawtransaction(&mut server, UInt256::zero());

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let tx = api
        .claim_gas_from_key_with_assert(wif, false)
        .await
        .expect("claim gas");
    assert_ne!(tx.script().last().copied(), Some(OpCode::ASSERT.byte()));
}

#[tokio::test]
async fn wallet_api_transfer_sends_transaction_and_returns_hash() {
    if !localhost_binding_permitted() {
        return;
    }

    let settings = ProtocolSettings::default_settings();
    let key = KeyPair::from_wif("KyXwTh1hB76RRMquSvnxZrJzQx7h9nQP2PCRL38v6VDb5ip3nf1p")
        .expect("key pair");
    let to_hash = UInt160::from_bytes(&[0x55u8; 20]).expect("to hash");
    let to_address = WalletHelper::to_address(&to_hash, settings.address_version);
    let expected_hash =
        UInt256::parse("0x0000000000000000000000000000000000000000000000000000000000000011")
            .expect("hash");

    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 2);
    mock_calculate_network_fee(&mut server, 0);
    mock_invokescript_any(&mut server, &invoke_response_integer(1_00000000));
    mock_sendrawtransaction(&mut server, expected_hash);

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let (tx, hash) = api
        .transfer_with_assert(
            &gas_hash().to_string(),
            &key,
            &to_address,
            BigInt::from(100u64),
            None,
            true,
        )
        .await
        .expect("transfer");
    assert_eq!(hash, expected_hash.to_string());
    assert_eq!(tx.script().last().copied(), Some(OpCode::ASSERT.byte()));
}

#[tokio::test]
async fn wallet_api_transfer_decimal_from_key_converts_amount() {
    if !localhost_binding_permitted() {
        return;
    }

    let settings = ProtocolSettings::default_settings();
    let wif = "KyXwTh1hB76RRMquSvnxZrJzQx7h9nQP2PCRL38v6VDb5ip3nf1p";
    let key = KeyPair::from_wif(wif).expect("key pair");
    let sender = key.get_script_hash();
    let to_hash = UInt160::from_bytes(&[0x88u8; 20]).expect("to hash");
    let to_address = WalletHelper::to_address(&to_hash, settings.address_version);
    let expected_hash =
        UInt256::parse("0x0000000000000000000000000000000000000000000000000000000000000044")
            .expect("hash");

    let token_hash = gas_hash();
    let amount = BigDecimal::new(BigInt::from(100u64), 0);
    let amount_integer = BigInt::from(10_000000000u64);

    let decimals_script =
        build_dynamic_call_script(&token_hash, "decimals", &[], CallFlags::ALL).expect("script");
    let decimals_script_b64 = general_purpose::STANDARD.encode(decimals_script);
    let transfer_script =
        build_transfer_script(&token_hash, &sender, &to_hash, &amount_integer, None, true);
    let transfer_script_b64 = general_purpose::STANDARD.encode(&transfer_script);

    let balance_script =
        build_hash160_call_script(&token_hash, "balanceOf", &sender, CallFlags::ALL)
            .expect("script");
    let balance_script_b64 = general_purpose::STANDARD.encode(balance_script);

    let mut server = Server::new_async().await;
    mock_invokescript(
        &mut server,
        &decimals_script_b64,
        &invoke_response_integer(8),
    );
    mock_invokescript(
        &mut server,
        &transfer_script_b64,
        &invoke_response_integer(1_00000000),
    );
    mock_invokescript(
        &mut server,
        &balance_script_b64,
        &invoke_response_integer(1_00000000),
    );
    mock_block_count(&mut server, 2);
    mock_calculate_network_fee(&mut server, 0);
    mock_sendrawtransaction(&mut server, expected_hash);

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let (tx, hash) = api
        .transfer_decimal_from_key_with_assert(
            &token_hash.to_string(),
            wif,
            &to_address,
            amount,
            None,
            true,
        )
        .await
        .expect("transfer");

    assert_eq!(hash, expected_hash.to_string());
    assert_eq!(tx.script(), transfer_script.as_slice());
    assert_eq!(tx.script().last().copied(), Some(OpCode::ASSERT.byte()));
}

#[tokio::test]
async fn wallet_api_transfer_multi_sig_requires_enough_keys() {
    let key = KeyPair::from_wif("KyXwTh1hB76RRMquSvnxZrJzQx7h9nQP2PCRL38v6VDb5ip3nf1p")
        .expect("key pair");
    let public_key = key.get_public_key_point().expect("public key");
    let to = UInt160::from_bytes(&[0x44u8; 20]).expect("to hash");

    let url = Url::parse("http://localhost").expect("url");
    let client = RpcClient::builder(url).build().expect("client");
    let api = WalletApi::new(Arc::new(client));

    let err = api
        .transfer_multi_sig(
            &gas_hash().to_string(),
            2,
            vec![public_key],
            vec![key],
            &to,
            BigInt::from(100u64),
            None,
            true,
        )
        .await
        .expect_err("insufficient keys");
    assert_eq!(err.to_string(), "Need at least 2 KeyPairs for signing!");
}

#[tokio::test]
async fn wallet_api_transfer_multi_sig_sends_transaction() {
    if !localhost_binding_permitted() {
        return;
    }

    let settings = ProtocolSettings::default_settings();
    let key = KeyPair::from_wif("KyXwTh1hB76RRMquSvnxZrJzQx7h9nQP2PCRL38v6VDb5ip3nf1p")
        .expect("key pair");
    let public_key = key.get_public_key_point().expect("public key");
    let to = UInt160::from_bytes(&[0x66u8; 20]).expect("to hash");
    let expected_hash =
        UInt256::parse("0x0000000000000000000000000000000000000000000000000000000000000022")
            .expect("hash");

    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 2);
    mock_calculate_network_fee(&mut server, 0);
    mock_invokescript_any(&mut server, &invoke_response_integer(1_00000000));
    mock_sendrawtransaction(&mut server, expected_hash);

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let (tx, hash) = api
        .transfer_multi_sig(
            &gas_hash().to_string(),
            1,
            vec![public_key],
            vec![key],
            &to,
            BigInt::from(100u64),
            None,
            true,
        )
        .await
        .expect("multi-sig transfer");

    assert_eq!(hash, expected_hash.to_string());
    assert_eq!(tx.script().last().copied(), Some(OpCode::ASSERT.byte()));
}

#[tokio::test]
async fn wallet_api_transfer_multi_sig_with_empty_string_data() {
    if !localhost_binding_permitted() {
        return;
    }

    let settings = ProtocolSettings::default_settings();
    let key = KeyPair::from_wif("KyXwTh1hB76RRMquSvnxZrJzQx7h9nQP2PCRL38v6VDb5ip3nf1p")
        .expect("key pair");
    let public_key = key.get_public_key_point().expect("public key");
    let to = UInt160::from_bytes(&[0x77u8; 20]).expect("to hash");
    let expected_hash =
        UInt256::parse("0x0000000000000000000000000000000000000000000000000000000000000033")
            .expect("hash");

    let sender =
        Contract::create_multi_sig_contract(1, std::slice::from_ref(&public_key)).script_hash();
    let amount = BigInt::from(100u64);
    let script = build_transfer_script(
        &gas_hash(),
        &sender,
        &to,
        &amount,
        Some(serde_json::Value::String(String::new())),
        true,
    );
    let script_b64 = general_purpose::STANDARD.encode(&script);

    let balance_script =
        build_hash160_call_script(&gas_hash(), "balanceOf", &sender, CallFlags::ALL)
            .expect("script");
    let balance_script_b64 = general_purpose::STANDARD.encode(balance_script);

    let mut server = Server::new_async().await;
    mock_invokescript(
        &mut server,
        &script_b64,
        &invoke_response_integer(1_00000000),
    );
    mock_invokescript(
        &mut server,
        &balance_script_b64,
        &invoke_response_integer(1_00000000),
    );
    mock_block_count(&mut server, 2);
    mock_calculate_network_fee(&mut server, 0);
    mock_sendrawtransaction(&mut server, expected_hash);

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let (tx, hash) = api
        .transfer_multi_sig(
            &gas_hash().to_string(),
            1,
            vec![public_key],
            vec![key],
            &to,
            amount,
            Some(serde_json::Value::String(String::new())),
            true,
        )
        .await
        .expect("multi-sig transfer");

    assert_eq!(hash, expected_hash.to_string());
    assert_eq!(tx.script(), script.as_slice());
    assert_eq!(tx.script().last().copied(), Some(OpCode::ASSERT.byte()));
}

#[tokio::test]
async fn wallet_api_wait_transaction_returns_confirmed_tx() {
    if !localhost_binding_permitted() {
        return;
    }

    let mut settings = ProtocolSettings::default_settings();
    settings.milliseconds_per_block = 2;
    let tx = Transaction::new();

    let Some(result_json) = load_rpc_case_result("getrawtransactionasync") else {
        return;
    };
    let response_body = rpc_response(Value::Object(result_json.clone()));

    let mut server = Server::new_async().await;
    let _m_tx = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(
            r#""method"\s*:\s*"getrawtransaction""#.into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .expect_at_least(1)
        .create();

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings.clone())
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let rpc_tx = api.wait_transaction(&tx).await.expect("wait tx");
    assert_eq!(rpc_tx.confirmations, Some(643));
    assert_eq!(
        rpc_tx.block_hash,
        result_json
            .get("blockhash")
            .and_then(neo_primitives::codec::json::as_csharp_string)
            .and_then(|s| UInt256::parse(&s).ok())
    );
}

#[tokio::test]
async fn wallet_api_wait_transaction_times_out() {
    if !localhost_binding_permitted() {
        return;
    }

    let mut settings = ProtocolSettings::default_settings();
    settings.milliseconds_per_block = 2;
    let tx = Transaction::new();

    let Some(mut unconfirmed) = load_rpc_case_result("getrawtransactionasync") else {
        return;
    };
    for key in ["confirmations", "blockhash", "blocktime", "vmstate"] {
        unconfirmed.remove(key);
    }
    let response_body = rpc_response(Value::Object(unconfirmed));

    let mut server = Server::new_async().await;
    let _m_tx = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(
            r#""method"\s*:\s*"getrawtransaction""#.into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .expect_at_least(1)
        .create();

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url)
        .protocol_settings(settings)
        .build()
        .expect("client");
    let api = WalletApi::new(Arc::new(client));

    let err = api
        .wait_transaction_with_timeout(&tx, 1)
        .await
        .expect_err("timeout");
    assert!(
        err.to_string().contains("Timeout"),
        "expected timeout error, got: {err}"
    );
}

#[tokio::test]
async fn wallet_api_unclaimed_gas_rejects_faulted_invoke_result() {
    if !localhost_binding_permitted() {
        return;
    }

    let mut server = Server::new_async().await;
    let _m_height = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(r#""method"\s*:\s*"getblockcount""#.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":100}"#)
        .expect(1)
        .create();
    let _m_invoke = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(r#""method"\s*:\s*"invokescript""#.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "script": "",
                    "state": "FAULT",
                    "gasconsumed": "100",
                    "exception": "boom",
                    "stack": [{"type": "Integer", "value": "123"}]
                }
            }"#,
        )
        .expect(1)
        .create();

    let url = Url::parse(&server.url()).expect("server url");
    let client = RpcClient::builder(url).build().expect("client");
    let api = WalletApi::new(Arc::new(client));
    let err = api
        .get_unclaimed_gas_from_hash(&UInt160::zero())
        .await
        .expect_err("FAULT unclaimedGas must fail");
    assert!(matches!(err, RpcError::InvalidResponse { .. }));
}
