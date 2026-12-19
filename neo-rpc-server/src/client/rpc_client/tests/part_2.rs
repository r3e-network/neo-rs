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
async fn get_block_hex_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(cases) = load_rpc_cases("getblockhexasync") else {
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
                format!(r#""method"\s*:\s*"getblock".*"params"\s*:\s*\[\s*{index}\s*\]"#),
            )
        } else if let Some(hash) = param.as_str().map(str::to_owned) {
            let escaped = escape(&hash);
            (
                hash.clone(),
                format!(r#""method"\s*:\s*"getblock".*"params"\s*:\s*\[\s*"{escaped}"\s*\]"#),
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
            .and_then(neo_primitives::codec::json::as_csharp_string)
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
        let actual = client
            .get_block_hex(&hash_or_index)
            .await
            .expect("block hex");
        assert_eq!(actual, expected);
    }
}

#[tokio::test]
async fn get_raw_mempool_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getrawmempoolasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_array())
        .expect("result")
        .iter()
        .filter(|item| !item.is_null())
        .filter_map(neo_primitives::codec::json::as_csharp_string)
        .collect::<Vec<_>>();

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getrawmempool".*"params"\s*:\s*\[\s*\]"#;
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
    let actual = client.get_raw_mempool().await.expect("raw mempool");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn get_raw_mempool_both_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getrawmempoolbothasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected_result = response
        .get("result")
        .and_then(|value| value.as_object())
        .expect("result");
    let expected = RpcRawMemPool::from_json(expected_result).expect("parse expected mempool");

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getrawmempool".*"params"\s*:\s*\[\s*true\s*\]"#;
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
        .get_raw_mempool_both()
        .await
        .expect("raw mempool both");
    assert_eq!(actual.height, expected.height);
    assert_eq!(actual.verified, expected.verified);
    assert_eq!(actual.unverified, expected.unverified);
}

#[tokio::test]
async fn get_raw_transaction_hex_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getrawtransactionhexasync") else {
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
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("result");

    let mut server = Server::new_async().await;
    let escaped = escape(&hash);
    let body_re =
        format!(r#""method"\s*:\s*"getrawtransaction".*"params"\s*:\s*\[\s*"{escaped}"\s*\]"#);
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
        .get_raw_transaction_hex(&hash)
        .await
        .expect("raw transaction hex");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn get_nep17_balances_parses_rpc_payload() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    let address = neo_primitives::UInt160::zero().to_address();
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"balance":[{{"assethash":"0x0000000000000000000000000000000000000000","amount":"5","lastupdatedblock":7}}],"address":"{address}"}}}}"#
    );

    let _m = server
        .mock("POST", "/")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let balances = client
        .get_nep17_balances(&address)
        .await
        .expect("parse balances");
    assert_eq!(balances.user_script_hash, neo_primitives::UInt160::zero());
    assert_eq!(balances.balances.len(), 1);
    assert_eq!(balances.balances[0].last_updated_block, 7);
}

#[tokio::test]
async fn get_nep17_transfers_parses_rpc_payload() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    let address = neo_primitives::UInt160::zero().to_address();
    let tx_hash = neo_primitives::UInt256::zero();
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"address":"{address}","sent":[],"received":[{{"assethash":"0x0000000000000000000000000000000000000000","transferaddress":"{address}","amount":"1","blockindex":7,"transfernotifyindex":0,"timestamp":0,"txhash":"{tx_hash}"}}]}}}}"#
    );

    let _m = server
        .mock("POST", "/")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    let transfers = client
        .get_nep17_transfers(&address, None, None)
        .await
        .expect("parse transfers");
    assert_eq!(transfers.user_script_hash, neo_primitives::UInt160::zero());
    assert!(transfers.sent.is_empty());
    assert_eq!(transfers.received.len(), 1);
    assert_eq!(transfers.received[0].amount.to_string(), "1");
}

#[tokio::test]
async fn get_storage_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(cases) = load_rpc_cases("getstorageasync") else {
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
        let hash_or_id = params.first().expect("hash or id");
        let key = params
            .get(1)
            .and_then(neo_primitives::codec::json::as_csharp_string)
            .expect("key");
        let response = case
            .get("Response")
            .and_then(|value| value.as_object())
            .expect("case response");
        let expected = response
            .get("result")
            .and_then(neo_primitives::codec::json::as_csharp_string)
            .expect("result");

        let (body_re, hash_or_id) = if let Some(hash) = hash_or_id.as_str().map(str::to_owned) {
            let escaped_hash = escape(&hash);
            let escaped_key = escape(&key);
            let body_re = format!(
                r#""method"\s*:\s*"getstorage".*"params"\s*:\s*\[\s*"{escaped_hash}"\s*,\s*"{escaped_key}"\s*\]"#
            );
            (body_re, hash.clone())
        } else if let Some(id) = hash_or_id.as_f64() {
            let id = id as i32;
            let id_string = id.to_string();
            let escaped_key = escape(&key);
            let body_re = format!(
                r#""method"\s*:\s*"getstorage".*"params"\s*:\s*\[\s*{id}\s*,\s*"{escaped_key}"\s*\]"#
            );
            (body_re, id_string)
        } else {
            panic!("invalid getstorage hash");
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
        let actual = client
            .get_storage(&hash_or_id, &key)
            .await
            .expect("storage value");
        assert_eq!(actual, expected);
    }
}

#[tokio::test]
async fn get_connection_count_matches_fixture() {
    let Some(fixture) =
        mock_no_param_fixture("getconnectioncountasync", "getconnectioncount").await
    else {
        return;
    };
    let expected = fixture
        .response
        .get("result")
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .expect("result") as u32;

    let actual = fixture
        .client
        .get_connection_count()
        .await
        .expect("connection count");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn get_committee_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getcommitteeasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .and_then(|value| value.as_array())
        .expect("result")
        .iter()
        .filter(|item| !item.is_null())
        .filter_map(neo_primitives::codec::json::as_csharp_string)
        .collect::<Vec<_>>();

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getcommittee".*"params"\s*:\s*\[\s*\]"#;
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
    let actual = client.get_committee().await.expect("committee");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn get_next_block_validators_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getnextblockvalidatorsasync") else {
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
        .map(|obj| RpcValidator::from_json(obj).expect("validator"))
        .collect::<Vec<_>>();

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getnextblockvalidators".*"params"\s*:\s*\[\s*\]"#;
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
        .get_next_block_validators()
        .await
        .expect("validators");
    assert_eq!(actual.len(), expected.len());
    assert_eq!(actual[0].public_key, expected[0].public_key);
    assert_eq!(actual[0].votes, expected[0].votes);
}

#[tokio::test]
async fn get_transaction_height_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("gettransactionheightasync") else {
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
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .expect("result") as u32;

    let mut server = Server::new_async().await;
    let escaped = escape(&hash);
    let body_re =
        format!(r#""method"\s*:\s*"gettransactionheight".*"params"\s*:\s*\[\s*"{escaped}"\s*\]"#);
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
        .get_transaction_height(&hash)
        .await
        .expect("transaction height");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn get_native_contracts_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getnativecontractsasync") else {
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
        .map(|obj| RpcContractState::from_json(obj).expect("contract state"))
        .collect::<Vec<_>>();

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"getnativecontracts".*"params"\s*:\s*\[\s*\]"#;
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
        .get_native_contracts()
        .await
        .expect("native contracts");
    assert_eq!(actual.len(), expected.len());
    for (left, right) in actual.iter().zip(expected.iter()) {
        assert_eq!(left.contract_state, right.contract_state);
    }
}

#[tokio::test]
async fn list_plugins_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("listpluginsasync") else {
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
        .map(|obj| RpcPlugin::from_json(obj).expect("plugin"))
        .collect::<Vec<_>>();

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"listplugins".*"params"\s*:\s*\[\s*\]"#;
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
    let actual = client.get_plugins().await.expect("plugins");
    assert_eq!(actual.len(), expected.len());
    for (left, right) in actual.iter().zip(expected.iter()) {
        assert_eq!(left.name, right.name);
        assert_eq!(left.version, right.version);
        assert_eq!(left.interfaces, right.interfaces);
        assert_eq!(left.category, right.category);
    }
}

#[tokio::test]
async fn close_wallet_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("closewalletasync") else {
        return;
    };
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .is_some_and(neo_primitives::codec::json::as_csharp_boolean);

    let mut server = Server::new_async().await;
    let body_re = r#""method"\s*:\s*"closewallet".*"params"\s*:\s*\[\s*\]"#;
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
        .rpc_send_async("closewallet", vec![])
        .await
        .expect("closewallet");
    assert_eq!(
        neo_primitives::codec::json::as_csharp_boolean(&actual),
        expected
    );
}

#[tokio::test]
async fn open_wallet_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("openwalletasync") else {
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
    let path = params
        .first()
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("path");
    let password = params
        .get(1)
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("password");
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response");
    let expected = response
        .get("result")
        .is_some_and(neo_primitives::codec::json::as_csharp_boolean);

    let mut server = Server::new_async().await;
    let escaped_path = escape(
        serde_json::to_string(&path)
            .expect("json path")
            .trim_matches('"'),
    );
    let escaped_password = escape(&password);
    let body_re = format!(
        r#""method"\s*:\s*"openwallet".*"params"\s*:\s*\[\s*"{escaped_path}"\s*,\s*"{escaped_password}"\s*\]"#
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
            "openwallet",
            vec![Value::String(path.clone()), Value::String(password.clone())],
        )
        .await
        .expect("openwallet");
    assert_eq!(
        neo_primitives::codec::json::as_csharp_boolean(&actual),
        expected
    );
}

#[tokio::test]
async fn get_new_address_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("getnewaddressasync") else {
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
    let body_re = r#""method"\s*:\s*"getnewaddress".*"params"\s*:\s*\[\s*\]"#;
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
        .rpc_send_async("getnewaddress", vec![])
        .await
        .expect("new address");
    assert_eq!(actual.as_str().map(str::to_owned), Some(expected));
}

#[tokio::test]
async fn dump_priv_key_matches_fixture() {
    if !localhost_binding_permitted() {
        return;
    }

    let Some(case) = load_rpc_case("dumpprivkeyasync") else {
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
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .expect("result");

    let mut server = Server::new_async().await;
    let escaped = escape(&address);
    let body_re = format!(r#""method"\s*:\s*"dumpprivkey".*"params"\s*:\s*\[\s*"{escaped}"\s*\]"#);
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
        .rpc_send_async("dumpprivkey", vec![Value::String(address.clone())])
        .await
        .expect("dumpprivkey");
    assert_eq!(actual.as_str().map(str::to_owned), Some(expected));
}
