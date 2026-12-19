//! Fixtures shared by the unit-test modules that drive the client against an
//! in-process `mockito` server.

use mockito::{Matcher, Server};
use regex::escape;
use serde_json::{Map, Value};
use std::net::TcpListener;

/// Reports whether the sandbox lets tests bind a loopback socket.
pub(super) fn localhost_binding_permitted() -> bool {
    TcpListener::bind("127.0.0.1:0").is_ok()
}

/// Wraps `result` in a JSON-RPC 2.0 success envelope.
pub(super) fn rpc_response(result: Value) -> String {
    let mut response = Map::new();
    response.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    response.insert(
        "id".to_string(),
        neo_primitives::codec::json::number_value(1.0),
    );
    response.insert("result".to_string(), result);
    Value::Object(response).to_string()
}

/// Builds an `invokescript` result: `HALT`, empty script, the given `stack`.
pub(super) fn invoke_response(stack: Vec<Value>, gas_consumed: i64) -> String {
    let mut result = Map::new();
    result.insert("script".to_string(), Value::String("00".to_string()));
    result.insert("state".to_string(), Value::String("HALT".to_string()));
    result.insert(
        "gasconsumed".to_string(),
        Value::String(gas_consumed.to_string()),
    );
    result.insert("stack".to_string(), Value::Array(stack));

    rpc_response(Value::Object(result))
}

/// Builds an `Integer` stack item carrying `value`.
pub(super) fn integer_stack_item(value: i64) -> Map<String, Value> {
    let mut item = Map::new();
    item.insert("type".to_string(), Value::String("Integer".to_string()));
    item.insert("value".to_string(), Value::String(value.to_string()));
    item
}

/// Builds an `invokescript` result whose only stack item is `value`.
pub(super) fn invoke_response_integer(value: i64) -> String {
    invoke_response(vec![Value::Object(integer_stack_item(value))], 0)
}

/// Builds an `invokescript` result with an empty stack.
pub(super) fn invoke_response_empty(gas_consumed: i64) -> String {
    invoke_response(Vec::new(), gas_consumed)
}

/// Answers exactly one `invokescript` request carrying the base64 `script_b64`.
pub(super) fn mock_invokescript(server: &mut Server, script_b64: &str, response_body: &str) {
    let pattern = format!(
        r#""method"\s*:\s*"invokescript".*"params"\s*:\s*\[\s*"{script}""#,
        script = escape(script_b64),
    );
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(pattern))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .expect(1)
        .create();
}

/// Answers any `invokescript` request, however often it arrives.
pub(super) fn mock_invokescript_any(server: &mut Server, response_body: &str) {
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(r#""method"\s*:\s*"invokescript""#.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(response_body)
        .expect_at_least(1)
        .create();
}

/// Answers exactly one `getblockcount` request with `count`.
pub(super) fn mock_block_count(server: &mut Server, count: u32) {
    let _m = server
        .mock("POST", "/")
        .match_body(Matcher::Regex(r#""method"\s*:\s*"getblockcount""#.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(rpc_response(neo_primitives::codec::json::number_value(
            count as f64,
        )))
        .expect(1)
        .create();
}

/// Answers `calculatenetworkfee` requests with `fee`, at least once.
pub(super) fn mock_calculate_network_fee(server: &mut Server, fee: i64) {
    network_fee_mock(server, fee).expect_at_least(1).create();
}

/// Answers exactly `hits` `calculatenetworkfee` requests with `fee`.
pub(super) fn mock_calculate_network_fee_exactly(server: &mut Server, fee: i64, hits: usize) {
    network_fee_mock(server, fee).expect(hits).create();
}

fn network_fee_mock(server: &mut Server, fee: i64) -> mockito::Mock {
    let mut result = Map::new();
    result.insert(
        "networkfee".to_string(),
        neo_primitives::codec::json::number_value(fee as f64),
    );
    server
        .mock("POST", "/")
        .match_body(Matcher::Regex(
            r#""method"\s*:\s*"calculatenetworkfee""#.into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(rpc_response(Value::Object(result)))
}
