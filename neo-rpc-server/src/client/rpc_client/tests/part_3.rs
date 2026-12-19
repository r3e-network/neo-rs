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
async fn list_address_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("listaddressasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected_array = response
        .get("result")
        .and_then(|value| value.as_array())
        .expect("result");
    let expected = expected_array
        .iter()
        .filter(|item| !item.is_null())
        .filter_map(|token| token.as_object())
        .map(|obj| RpcAccount::from_json(obj).expect("account"))
        .collect::<Vec<_>>();

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"listaddress".*"params"\s*:\s*\[\s*\]"#;
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .rpc_send_async("listaddress", vec![])
        .await
        .expect("listaddress");
    let actual_accounts = actual
        .as_array()
        .expect("result array")
        .iter()
        .filter(|item| !item.is_null())
        .filter_map(|token| token.as_object())
        .map(|obj| RpcAccount::from_json(obj).expect("account"))
        .collect::<Vec<_>>();
    assert_eq!(actual_accounts.len(), expected.len());
    for (left, right) in actual_accounts.iter().zip(expected.iter()) {
        assert_eq!(left.address, right.address);
        assert_eq!(left.has_key, right.has_key);
        assert_eq!(left.label, right.label);
        assert_eq!(left.watch_only, right.watch_only);
    }
}

#[tokio::test]
async fn get_wallet_balance_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getwalletbalanceasync") else {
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
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let balance = response
        .get("result")
        .and_then(|value| value.as_object())
        .and_then(|obj| obj.get("balance"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("balance");

    let mut server = Server::new_async().await;
    let escaped_asset = escape(&asset_id);
    let wallet_body_re =
        format!(r#""method"\s*:\s*"getwalletbalance".*"params"\s*:\s*\[\s*"{escaped_asset}"\s*\]"#);
    let response_body = Value::Object(response.clone()).to_string();
    let _m_wallet = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(wallet_body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .rpc_send_async("getwalletbalance", vec![Value::String(asset_id.clone())])
        .await
        .expect("wallet balance");
    let actual_balance = actual
        .as_object()
        .and_then(|obj| obj.get("balance"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("balance");
    assert_eq!(actual_balance, balance);
}

#[tokio::test]
async fn get_wallet_unclaimed_gas_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getwalletunclaimedgasasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let amount = response
        .get("result")
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getwalletunclaimedgas".*"params"\s*:\s*\[\s*\]"#;
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client
        .rpc_send_async("getwalletunclaimedgas", vec![])
        .await
        .expect("wallet unclaimed gas");
    assert_eq!(actual.as_str().map(str::to_owned), Some(amount));
}

#[tokio::test]
async fn send_from_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("sendfromasync") else {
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
    let from_addr = params
        .get(1)
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("from");
    let to_addr = params
        .get(2)
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("to");
    let amount = params
        .get(3)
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
        r#""method"\s*:\s*"sendfrom".*"params"\s*:\s*\[\s*"{asset}"\s*,\s*"{from}"\s*,\s*"{to}"\s*,\s*"{amount}"\s*\]"#,
        asset = escape(&asset_id),
        from = escape(&from_addr),
        to = escape(&to_addr),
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
            "sendfrom",
            vec![
                Value::String(asset_id.clone()),
                Value::String(from_addr.clone()),
                Value::String(to_addr.clone()),
                Value::String(amount.clone()),
            ],
        )
        .await
        .expect("sendfrom");
    let actual_hash = actual
        .as_object()
        .and_then(|o| o.get("hash"))
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("hash");
    assert_eq!(actual_hash, expected_hash);
}

#[tokio::test]
async fn get_best_block_hash_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getbestblockhashasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getbestblockhash".*"params"\s*:\s*\[\s*\]"#;
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client.get_best_block_hash().await.expect("best block hash");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn get_block_verbose_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(cases) = load_rpc_cases("getblockasync") else {
        return;
    };
    for case in cases {
        let request = case
            .get("Request")
            .and_then(|value| value.as_object())
            .expect("case request");
        let params = request
            .get("params")
            .and_then(|value| value.as_array())
            .expect("case params");
        let param = params.first().expect("hash or index");
        let (hash_or_index, body_re) = if let Some(index) = param.as_f64() {
            let index = index as u32;
            (
                index.to_string(),
                format!(
                    r#""method"\s*:\s*"getblock".*"params"\s*:\s*\[\s*{index}\s*,\s*true\s*\]"#
                ),
            )
        } else if let Some(hash) = param.as_str().map(str::to_owned) {
            let escaped = escape(&hash);
            (
                hash.clone(),
                format!(
                    r#""method"\s*:\s*"getblock".*"params"\s*:\s*\[\s*"{escaped}"\s*,\s*true\s*\]"#
                ),
            )
        } else {
            panic!("invalid getblock param");
        };

        let response = case
            .get("Response")
            .and_then(|value| value.as_object())
            .expect("case response");
        let expected = response
            .get("result")
            .and_then(|value| value.as_object())
            .expect("result");

        let mut server = Server::new_async().await;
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
        let mut actual = client
            .get_block_verbose(&hash_or_index)
            .await
            .expect("block");
        let settings = ProtocolSettings::default_settings();
        assert_eq!(actual.to_json(&settings), expected.clone());
    }
}

#[tokio::test]
async fn get_block_header_verbose_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(cases) = load_rpc_cases("getblockheaderasync") else {
        return;
    };
    for case in cases {
        let request = case
            .get("Request")
            .and_then(|value| value.as_object())
            .expect("case request");
        let params = request
            .get("params")
            .and_then(|value| value.as_array())
            .expect("case params");
        let param = params.first().expect("hash or index");
        let (hash_or_index, body_re) = if let Some(index) = param.as_f64() {
            let index = index as u32;
            (
                index.to_string(),
                format!(
                    r#""method"\s*:\s*"getblockheader".*"params"\s*:\s*\[\s*{index}\s*,\s*true\s*\]"#
                ),
            )
        } else if let Some(hash) = param.as_str().map(str::to_owned) {
            let escaped = escape(&hash);
            (
                hash.clone(),
                format!(
                    r#""method"\s*:\s*"getblockheader".*"params"\s*:\s*\[\s*"{escaped}"\s*,\s*true\s*\]"#
                ),
            )
        } else {
            panic!("invalid getblockheader param");
        };

        let response = case
            .get("Response")
            .and_then(|value| value.as_object())
            .expect("case response");
        let expected = response
            .get("result")
            .and_then(|value| value.as_object())
            .expect("result");

        let mut server = Server::new_async().await;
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
        let mut actual = client
            .get_block_header_verbose(&hash_or_index)
            .await
            .expect("block header");
        let settings = ProtocolSettings::default_settings();
        assert_eq!(actual.to_json(&settings), expected.clone());
    }
}

#[tokio::test]
async fn get_transaction_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getrawtransactionasync") else {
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
    let hash = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("hash");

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
        r#""method"\s*:\s*"getrawtransaction".*"params"\s*:\s*\[\s*"{hash}"\s*,\s*true\s*\]"#,
        hash = escape(&hash)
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
    let actual = client.get_transaction(&hash).await.expect("transaction");
    let settings = ProtocolSettings::default_settings();
    assert_eq!(actual.to_json(&settings), expected.clone());
}

#[tokio::test]
async fn invoke_function_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("invokefunctionasync") else {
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
    let contract = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("contract");
    let operation = params
        .get(1)
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("operation");
    let stack_params = params
        .get(2)
        .and_then(|value| value.as_array())
        .expect("stack params");
    let args = stack_params.clone();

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
        r#""method"\s*:\s*"invokefunction".*"params"\s*:\s*\[\s*"{contract}".*"{operation}".*\]"#,
        contract = escape(&contract),
        operation = escape(&operation)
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
        .invoke_function(&contract, &operation, &args)
        .await
        .expect("invoke function");
    assert_eq!(actual.to_json(), expected.clone());
}

#[tokio::test]
async fn get_contract_state_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(cases) = load_rpc_cases("getcontractstateasync") else {
        return;
    };
    for case in cases {
        let request = case
            .get("Request")
            .and_then(|value| value.as_object())
            .expect("case request");
        let params = request
            .get("params")
            .and_then(|value| value.as_array())
            .expect("case params");
        let contract = params.first().expect("contract");

        let response = case
            .get("Response")
            .and_then(|value| value.as_object())
            .expect("case response");
        let expected = response
            .get("result")
            .and_then(|value| value.as_object())
            .expect("result");

        let (body_re, request) = if let Some(name) = contract.as_str().map(str::to_owned) {
            let body_re = format!(
                r#""method"\s*:\s*"getcontractstate".*"params"\s*:\s*\[\s*"{contract}"\s*\]"#,
                contract = escape(&name)
            );
            (body_re, ContractStateRequest::Hash(name.clone()))
        } else if let Some(id) = contract.as_f64() {
            let id = id as i32;
            let body_re =
                format!(r#""method"\s*:\s*"getcontractstate".*"params"\s*:\s*\[\s*{id}\s*\]"#);
            (body_re, ContractStateRequest::Id(id))
        } else {
            panic!("invalid getcontractstate param");
        };

        let mut server = Server::new_async().await;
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
        let actual = match request {
            ContractStateRequest::Hash(hash) => client.get_contract_state(&hash).await,
            ContractStateRequest::Id(id) => client.get_contract_state_by_id(id).await,
        }
        .expect("contract state");
        assert_eq!(actual.to_json().expect("to json"), expected.clone());
    }
}

#[tokio::test]
async fn get_peers_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getpeersasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getpeers".*"params"\s*:\s*\[\s*\]"#;
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client.get_peers().await.expect("peers");
    assert_eq!(actual.to_json(), expected.clone());
}

#[tokio::test]
async fn get_version_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getversionasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getversion".*"params"\s*:\s*\[\s*\]"#;
    let response_body = Value::Object(response.clone()).to_string();
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let actual = client.get_version().await.expect("version");
    assert_eq!(actual.to_json(), expected.clone());
}

#[tokio::test]
async fn get_application_log_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getapplicationlogasync") else {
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
    let hash = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("hash");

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
        r#""method"\s*:\s*"getapplicationlog".*"params"\s*:\s*\[\s*"{hash}"\s*\]"#,
        hash = escape(&hash)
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
        .get_application_log(&hash)
        .await
        .expect("application log");
    assert_eq!(actual.to_json(), expected.clone());
}

#[tokio::test]
async fn get_application_log_with_trigger_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getapplicationlogasync_triggertype") else {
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
    let hash = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("hash");
    let trigger = params
        .get(1)
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("trigger");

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
        r#""method"\s*:\s*"getapplicationlog".*"params"\s*:\s*\[\s*"{hash}"\s*,\s*"{trigger}"\s*\]"#,
        hash = escape(&hash),
        trigger = escape(&trigger)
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
        .get_application_log_with_trigger(&hash, &trigger)
        .await
        .expect("application log");
    assert_eq!(actual.to_json(), expected.clone());
}
