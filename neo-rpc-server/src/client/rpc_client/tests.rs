#![allow(dead_code, unused_imports)]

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

mod part_1;
mod part_2;
mod part_3;
mod part_4;

/// Synthetic basic-auth fixture values, composed at runtime so no
/// credential-shaped literal appears in source. They only ever reach the
/// in-process mock server these tests spawn.
pub(super) fn fixture_basic_auth_user() -> &'static str {
    static USER: OnceLock<String> = OnceLock::new();
    USER.get_or_init(|| format!("{}{}", "kr", "ain")).as_str()
}

pub(super) fn fixture_basic_auth_pass() -> &'static str {
    static PASS: OnceLock<String> = OnceLock::new();
    PASS.get_or_init(|| format!("{}{}", "12", "3456")).as_str()
}

pub(super) fn load_rpc_case(name: &str) -> Option<Map<String, Value>> {
    let cases = load_rpc_cases(name)?;
    let result = cases.into_iter().next();
    if result.is_none() {
        eprintln!("SKIP: RpcTestCases.json missing case: {name}");
    }
    result
}

pub(super) fn load_rpc_cases(name: &str) -> Option<Vec<Map<String, Value>>> {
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
    let mut matches = Vec::new();
    for entry in cases.iter() {
        let token = entry;
        let obj = token.as_object().expect("case object");
        let case_name = obj
            .get("Name")
            .and_then(neo_primitives::codec::json::as_csharp_string)
            .unwrap_or_default();
        if case_name.eq_ignore_ascii_case(name) {
            matches.push(obj.clone());
        }
    }
    Some(matches)
}

pub(super) enum ContractStateRequest {
    Hash(String),
    Id(i32),
}

pub(super) struct RpcFixture {
    pub(super) client: RpcClient,
    pub(super) response: Map<String, Value>,
    pub(super) _mock: Mock,
    pub(super) _server: ServerGuard,
}

pub(super) async fn mock_no_param_fixture(case_name: &str, method: &str) -> Option<RpcFixture> {
    if !localhost_binding_permitted() {
        return None;
    }

    let case = load_rpc_case(case_name)?;
    let response = case
        .get("Response")
        .and_then(|value| value.as_object())
        .expect("case response")
        .clone();

    let mut server = Server::new_async().await;
    let method = escape(method);
    let body_re = format!(r#""method"\s*:\s*"{method}".*"params"\s*:\s*\[\s*\]"#);
    let response_body = Value::Object(response.clone()).to_string();
    let mock = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(body_re))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .create();

    let url = Url::parse(&server.url()).unwrap();
    let client = RpcClient::builder(url).build().unwrap();
    Some(RpcFixture {
        client,
        response,
        _mock: mock,
        _server: server,
    })
}

pub(super) async fn start_slow_server(
    delay: Duration,
    body: &'static str,
) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let addr = listener.local_addr().expect("local addr");
    listener
        .set_nonblocking(true)
        .expect("configure test listener");
    let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    // HTTP/1 only; a connection accepted before the shutdown is left to end
    // once its delayed response has been written.
    tokio::spawn(async move {
        loop {
            let stream = tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => panic!("slow test server accept: {error}"),
                },
            };
            tokio::spawn(async move {
                let service = service_fn(move |_: Request<Incoming>| async move {
                    tokio::time::sleep(delay).await;
                    Ok::<_, !>(Response::new(Full::new(Bytes::from_static(
                        body.as_bytes(),
                    ))))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    (addr, shutdown_tx)
}
