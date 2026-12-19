#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::client::models::{
    RpcAccount, RpcContractState, RpcPlugin, RpcRawMemPool, RpcRequest, RpcValidator,
};
use crate::client::test_helpers::localhost_binding_permitted;
use base64::{Engine as _, engine::general_purpose};
use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use mockito::{Matcher, Mock, Server, ServerGuard};
use neo_primitives::UInt256;
use neo_primitives::codec::SerializableExtensions;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Transaction;
use neo_protocol::payloads::block::Block;
use num_bigint::BigInt;
use regex::escape;
use serde_json::{Map, Value};
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::oneshot;

#[tokio::test]
async fn validate_address_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("validateaddressasync") else {
        return;
    };
    let request = case
        .get("Request")
        .and_then(|value| value.as_object())
        .expect("case request");
    let params = request
        .get("params")
        .and_then(|value| value.as_array())
        .expect("case params");
    let address = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("address");

    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = format!(
        r#""method"\s*:\s*"validateaddress".*"params"\s*:\s*\[\s*"{address}"\s*\]"#,
        address = escape(&address)
    );
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .rpc_send_async("validateaddress", vec![Value::String(address.clone())])
        .await
        .expect("validate address");
    assert_eq!(actual, Value::Object(expected.clone()));
}

#[tokio::test]
async fn import_priv_key_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("importprivkeyasync") else {
        return;
    };
    let request = case
        .get("Request")
        .and_then(|value| value.as_object())
        .expect("case request");
    let params = request
        .get("params")
        .and_then(|value| value.as_array())
        .expect("case params");
    let wif = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("wif");

    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = format!(
        r#""method"\s*:\s*"importprivkey".*"params"\s*:\s*\[\s*"{wif}"\s*\]"#,
        wif = escape(&wif)
    );
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .rpc_send_async("importprivkey", vec![Value::String(wif.clone())])
        .await
        .expect("import");
    assert_eq!(actual, Value::Object(expected.clone()));
}

#[tokio::test]
async fn get_unclaimed_gas_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getunclaimedgasasync") else {
        return;
    };
    let request = case
        .get("Request")
        .and_then(|value| value.as_object())
        .expect("case request");
    let params = request
        .get("params")
        .and_then(|value| value.as_array())
        .expect("case params");
    let address = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("address");

    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = format!(
        r#""method"\s*:\s*"getunclaimedgas".*"params"\s*:\s*\[\s*"{address}"\s*\]"#,
        address = escape(&address)
    );
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .rpc_send_async("getunclaimedgas", vec![Value::String(address.clone())])
        .await
        .expect("unclaimed gas");
    assert_eq!(actual, Value::Object(expected.clone()));
}

#[tokio::test]
async fn get_nep17_transfers_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getnep17transfersasync") else {
        return;
    };
    let request = case
        .get("Request")
        .and_then(|value| value.as_object())
        .expect("case request");
    let params = request
        .get("params")
        .and_then(|value| value.as_array())
        .expect("case params");
    let address = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("address");
    let start_time = params
        .get(1)
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .map(|value| value as u64);
    let end_time = params
        .get(2)
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .map(|value| value as u64);

    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = format!(
        r#""method"\s*:\s*"getnep17transfers".*"params"\s*:\s*\[\s*"{address}""#,
        address = escape(&address)
    );
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .get_nep17_transfers(&address, start_time, end_time)
        .await
        .expect("nep17 transfers");
    let settings = ProtocolSettings::default_settings();
    assert_eq!(actual.to_json(&settings), expected.clone());
}

#[tokio::test]
async fn get_nep17_transfers_accepts_null_transfer_address() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getnep17transfersasync_with_null_transferaddress") else {
        return;
    };
    let request = case
        .get("Request")
        .and_then(|value| value.as_object())
        .expect("case request");
    let params = request
        .get("params")
        .and_then(|value| value.as_array())
        .expect("case params");
    let address = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("address");
    let start_time = params
        .get(1)
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .map(|value| value as u64);
    let end_time = params
        .get(2)
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .map(|value| value as u64);

    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = format!(
        r#""method"\s*:\s*"getnep17transfers".*"params"\s*:\s*\[\s*"{address}""#,
        address = escape(&address)
    );
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .get_nep17_transfers(&address, start_time, end_time)
        .await
        .expect("nep17 transfers");
    let settings = ProtocolSettings::default_settings();
    assert_eq!(actual.to_json(&settings), expected.clone());
}

#[tokio::test]
async fn get_nep17_balances_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getnep17balancesasync") else {
        return;
    };
    let request = case
        .get("Request")
        .and_then(|value| value.as_object())
        .expect("case request");
    let params = request
        .get("params")
        .and_then(|value| value.as_array())
        .expect("case params");
    let address = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("address");

    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = format!(
        r#""method"\s*:\s*"getnep17balances".*"params"\s*:\s*\[\s*"{address}"\s*\]"#,
        address = escape(&address)
    );
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .get_nep17_balances(&address)
        .await
        .expect("nep17 balances");
    let settings = ProtocolSettings::default_settings();
    assert_eq!(actual.to_json(&settings), expected.clone());
}

#[tokio::test]
async fn send_to_address_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("sendtoaddressasync") else {
        return;
    };
    let request = case
        .get("Request")
        .and_then(|value| value.as_object())
        .expect("case request");
    let params = request
        .get("params")
        .and_then(|value| value.as_array())
        .expect("case params");
    let asset_id = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("asset");
    let address = params
        .get(1)
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("address");
    let amount = params
        .get(2)
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("amount");
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected_hash = response
        .get("result")
        .and_then(|value| value.as_object())
        .and_then(|obj| obj.get("hash"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("hash");

    let mut server = Server::new_async().await;
    let body_re = format!(
        r#""method"\s*:\s*"sendtoaddress".*"params"\s*:\s*\[\s*"{asset}"\s*,\s*"{address}"\s*,\s*"{amount}"\s*\]"#,
        asset = escape(&asset_id),
        address = escape(&address),
        amount = escape(&amount),
    );
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .rpc_send_async(
            "sendtoaddress",
            vec![
                Value::String(asset_id.clone()),
                Value::String(address.clone()),
                Value::String(amount.clone()),
            ],
        )
        .await
        .expect("sendtoaddress");
    let actual_hash = actual
        .as_object()
        .and_then(|o| o.get("hash"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("hash");
    assert_eq!(actual_hash, expected_hash);
}

#[tokio::test]
async fn send_many_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("sendmanyasync") else {
        return;
    };
    let request = case
        .get("Request")
        .and_then(|value| value.as_object())
        .expect("case request");
    let params = request
        .get("params")
        .and_then(|value| value.as_array())
        .expect("case params");
    let from_addr = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("from");
    let outputs = params
        .get(1)
        .and_then(|value| value.as_array())
        .expect("outputs");
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected_hash = response
        .get("result")
        .and_then(|value| value.as_object())
        .and_then(|obj| obj.get("hash"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("hash");

    let mut server = Server::new_async().await;
    let escaped_from = escape(&from_addr);
    let first_asset = outputs
        .first()
        .and_then(|token| token.as_object())
        .and_then(|obj| obj.get("asset"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("asset");
    let second_asset = outputs
        .get(1)
        .and_then(|token| token.as_object())
        .and_then(|obj| obj.get("asset"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("asset");
    let body_re = format!(
        r#"(?s)"method"\s*:\s*"sendmany".*"params"\s*:\s*\[\s*"{escaped_from}".*"{first_asset}".*"{second_asset}".*\]"#,
        escaped_from = escaped_from,
        first_asset = escape(&first_asset),
        second_asset = escape(&second_asset),
    );
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .rpc_send_async(
            "sendmany",
            vec![
                Value::String(from_addr.clone()),
                Value::Array(outputs.clone()),
            ],
        )
        .await
        .expect("sendmany");
    let actual_hash = actual
        .as_object()
        .and_then(|o| o.get("hash"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("hash");
    assert_eq!(actual_hash, expected_hash);
}

#[tokio::test]
async fn get_nep17_transfers_fills_zero_start_when_only_end_time_set() {
    if !crate::client::test_helpers::localhost_binding_permitted() {
        return;
    }

    let mut server = Server::new_async().await;
    let body_re = r#"(?s)"method"\s*:\s*"getnep17transfers".*"params"\s*:\s*\[\s*"NNLi44dJNXtDNSBkofB48aTVYtb1zZrNEs"\s*,\s*0\s*,\s*123456\s*\]"#;
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re.to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"address":"NNLi44dJNXtDNSBkofB48aTVYtb1zZrNEs","sent":[],"received":[]}}"#)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let transfers = client
        .get_nep17_transfers("NNLi44dJNXtDNSBkofB48aTVYtb1zZrNEs", None, Some(123456))
        .await
        .expect("get_nep17_transfers");
    assert!(transfers.sent.is_empty());
    assert!(transfers.received.is_empty());
}

#[tokio::test]
async fn invoke_script_with_signers_uses_neo_json_scopes() {
    if !crate::client::test_helpers::localhost_binding_permitted() {
        return;
    }

    let mut server = Server::new_async().await;
    let body_re = r#"(?s)"method"\s*:\s*"invokescript".*"scopes"\s*:\s*"CalledByEntry""#;
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re.to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"script":"00","state":"HALT","gasconsumed":"0","stack":[]}}"#)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let signer = neo_protocol::payloads::Signer::new(
        neo_primitives::UInt160::zero(),
        neo_primitives::WitnessScope::CALLED_BY_ENTRY,
    );
    let result = client
        .invoke_script_with_signers(&[0x00], &[signer])
        .await
        .expect("invoke_script_with_signers");
    assert_eq!(result.script, "00");
}
