use serde_json::{Map, Value};
use std::fs;
use std::path::PathBuf;

pub(crate) fn rpc_case_request(name: &str) -> Option<Map<String, Value>> {
    let case = rpc_case(name)?;
    Some(
        case.get("Request")
            .and_then(Value::as_object)
            .expect("case request")
            .clone(),
    )
}

pub(crate) fn rpc_case_result(name: &str) -> Option<Map<String, Value>> {
    let response = rpc_case_response(name)?;
    Some(
        response
            .get("result")
            .and_then(Value::as_object)
            .expect("case result")
            .clone(),
    )
}

pub(crate) fn rpc_case_response(name: &str) -> Option<Map<String, Value>> {
    let case = rpc_case(name)?;
    Some(
        case.get("Response")
            .and_then(Value::as_object)
            .expect("case response")
            .clone(),
    )
}

pub(crate) fn rpc_case_result_array(name: &str) -> Option<Vec<Value>> {
    let response = rpc_case_response(name)?;
    Some(
        response
            .get("result")
            .and_then(Value::as_array)
            .expect("case result")
            .clone(),
    )
}

pub(crate) fn rpc_case_params(name: &str) -> Option<Vec<Value>> {
    let request = rpc_case_request(name)?;
    Some(
        request
            .get("params")
            .and_then(Value::as_array)
            .expect("case params")
            .clone(),
    )
}

/// Reads the wire case through serde and checks it renders back identically.
///
/// The serde impls delegate to `from_json`/`to_json`, so this proves the two
/// paths agree on the wire form.
#[allow(dead_code)]
pub(crate) fn assert_serde_wire_roundtrip<T>(case: &str, expected: &Map<String, Value>)
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let text = serde_json::to_string(expected).expect("serialize wire json");
    let wire: serde_json::Value = serde_json::from_str(&text).expect("wire json");
    let parsed: T = serde_json::from_value(wire.clone())
        .unwrap_or_else(|err| panic!("{case}: serde parse: {err}"));
    let rendered =
        serde_json::to_value(&parsed).unwrap_or_else(|err| panic!("{case}: serde render: {err}"));
    assert_eq!(rendered, wire, "{case}: serde wire form");
}

fn rpc_case(name: &str) -> Option<Map<String, Value>> {
    let path = rpc_test_cases_path();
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
            return Some(obj.clone());
        }
    }

    eprintln!("SKIP: RpcTestCases.json missing case: {name}");
    None
}

fn rpc_test_cases_path() -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("..");
    path.push("neo_csharp");
    path.push("node");
    path.push("tests");
    path.push("Neo.Network.RPC.Tests");
    path.push("RpcTestCases.json");
    path
}
