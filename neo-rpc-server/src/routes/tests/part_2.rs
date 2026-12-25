#![allow(dead_code, unused_imports)]

use super::super::cors::verify_basic_auth;
use super::super::handlers::process_body;
use super::super::*;
use super::*;
use crate::middleware::{RateLimitCheckResult, RateLimitTier};
use crate::rpc_server::RpcHandler;
use crate::rpc_server::RpcMethodDescriptor;
use crate::rpc_server_blockchain::RpcServerBlockchain;
use crate::rpc_server_node::RpcServerNode;
use crate::rpc_server_settings::RpcServerConfig;
use crate::test_support::{build_signed_transaction, persist_transaction_record, test_system};
use axum::http::header::{ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_ORIGIN, VARY};
use neo_cryptography::Base64;
use neo_protocol::ProtocolSettings;
use neo_wallets::KeyPair;
use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test(flavor = "multi_thread")]
async fn wallet_method_reaches_its_handler_with_valid_credentials() {
    let auth = Arc::new(Some(test_credentials()));
    let (_server, filters) = build_filters_with_auth(auth, true);
    let body = br#"{"jsonrpc": "2.0", "method": "getnewaddress", "params": [], "id": 1}"#;

    let header = basic_header("testuser", "testpass");
    let (response, unauthorized) = process_body(&filters, Some(&header), body, None);
    assert!(!unauthorized);
    assert_eq!(
        error_code(&response.expect("response")),
        Some(RpcError::no_opened_wallet().code() as i64)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn protected_method_succeeds_with_valid_credentials() {
    let public_calls = Arc::new(AtomicUsize::new(0));
    let protected_calls = Arc::new(AtomicUsize::new(0));
    let server = build_server_with_protected_counter(
        Arc::clone(&public_calls),
        Arc::clone(&protected_calls),
    );
    let filters = filters_for(&server, Some(test_credentials()));
    let body = br#"{"jsonrpc": "2.0", "method": "secret", "params": [], "id": 7}"#;

    let header = basic_header("testuser", "testpass");
    let (response, unauthorized) = process_body(&filters, Some(&header), body, None);
    assert!(!unauthorized);
    let response = response.expect("response");
    assert_eq!(
        response.get("result").and_then(Value::as_str),
        Some("classified")
    );
    assert_eq!(response.get("id").and_then(Value::as_i64), Some(7));
    assert_eq!(protected_calls.load(Ordering::SeqCst), 1);

    for header in [None, Some(basic_header("testuser", "wrong"))] {
        let (response, unauthorized) = process_body(&filters, header.as_deref(), body, None);
        assert!(unauthorized);
        assert_eq!(
            error_code(&response.expect("response")),
            Some(ACCESS_DENIED)
        );
    }
    assert_eq!(protected_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn protected_method_is_never_invoked_without_auth_config() {
    let public_calls = Arc::new(AtomicUsize::new(0));
    let protected_calls = Arc::new(AtomicUsize::new(0));
    let server = build_server_with_protected_counter(
        Arc::clone(&public_calls),
        Arc::clone(&protected_calls),
    );
    let filters = filters_for(&server, None);

    // Single call, with and without a (necessarily meaningless) header.
    let single = br#"{"jsonrpc": "2.0", "method": "secret", "params": [], "id": 1}"#;
    for header in [None, Some(basic_header("testuser", "testpass"))] {
        let (response, unauthorized) = process_body(&filters, header.as_deref(), single, None);
        assert!(unauthorized);
        assert_eq!(
            error_code(&response.expect("response")),
            Some(ACCESS_DENIED)
        );
    }

    // Method names are matched case-insensitively; so is the guard.
    let shouting = br#"{"jsonrpc": "2.0", "method": "SECRET", "params": [], "id": 1}"#;
    let (response, unauthorized) = process_body(&filters, None, shouting, None);
    assert!(unauthorized);
    assert_eq!(
        error_code(&response.expect("response")),
        Some(ACCESS_DENIED)
    );

    // Notification: no JSON response, and still no invocation.
    let notification = br#"{"jsonrpc": "2.0", "method": "secret", "params": []}"#;
    let (response, unauthorized) = process_body(&filters, None, notification, None);
    assert!(unauthorized);
    assert!(response.is_none());

    // Mixed batch: the public call is answered, the protected call is denied.
    let batch = br#"[
        {"jsonrpc": "2.0", "method": "ping", "params": [], "id": 1},
        {"jsonrpc": "2.0", "method": "secret", "params": [], "id": 2},
        {"jsonrpc": "2.0", "method": "secret", "params": []}
    ]"#;
    let (response, unauthorized) = process_body(&filters, None, batch, None);
    assert!(unauthorized);
    let response = response.expect("response");
    let entries = response.as_array().expect("batch array");
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0].get("result").and_then(Value::as_str),
        Some("pong")
    );
    assert_eq!(entries[0].get("id").and_then(Value::as_i64), Some(1));
    assert_eq!(error_code(&entries[1]), Some(ACCESS_DENIED));
    assert_eq!(entries[1].get("id").and_then(Value::as_i64), Some(2));

    assert_eq!(public_calls.load(Ordering::SeqCst), 1);
    assert_eq!(protected_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn protected_method_over_http_is_refused_without_a_challenge() {
    let public_calls = Arc::new(AtomicUsize::new(0));
    let protected_calls = Arc::new(AtomicUsize::new(0));
    let server = build_server_with_protected_counter(
        Arc::clone(&public_calls),
        Arc::clone(&protected_calls),
    );
    let routes = routes_for(&server, None);

    let body_bytes = r#"{"jsonrpc": "2.0", "method": "secret", "params": [], "id": 1}"#;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header(CONTENT_LENGTH, body_bytes.len())
        .body(axum::body::Body::from(body_bytes))
        .expect("request");
    let (status, headers, resp_body) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Nothing is configured, so there is nothing a client could supply.
    assert!(headers.get(WWW_AUTHENTICATE).is_none());
    let body: Value = serde_json::from_slice(&resp_body).expect("json body");
    assert_eq!(error_code(&body), Some(ACCESS_DENIED));

    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/?jsonrpc=2.0&id=1&method=secret&params=%5B%5D")
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, headers, resp_body) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(WWW_AUTHENTICATE).is_none());
    let body: Value = serde_json::from_slice(&resp_body).expect("json body");
    assert_eq!(error_code(&body), Some(-32600));

    // Public methods stay open when nothing is configured.
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/?jsonrpc=2.0&id=1&method=ping&params=%5B%5D")
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, _, resp_body) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&resp_body).expect("json body");
    assert_eq!(body.get("result").and_then(Value::as_str), Some("pong"));

    assert_eq!(public_calls.load(Ordering::SeqCst), 1);
    assert_eq!(protected_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn protected_method_over_http_runs_with_valid_credentials() {
    let public_calls = Arc::new(AtomicUsize::new(0));
    let protected_calls = Arc::new(AtomicUsize::new(0));
    let server = build_server_with_protected_counter(
        Arc::clone(&public_calls),
        Arc::clone(&protected_calls),
    );
    let routes = routes_for(&server, Some(test_credentials()));
    let header = basic_header("testuser", "testpass");

    let body_bytes = r#"{"jsonrpc": "2.0", "method": "secret", "params": [], "id": 1}"#;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("authorization", &header)
        .header(CONTENT_LENGTH, body_bytes.len())
        .body(axum::body::Body::from(body_bytes))
        .expect("request");
    let (status, _, resp_body) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&resp_body).expect("json body");
    assert_eq!(
        body.get("result").and_then(Value::as_str),
        Some("classified")
    );

    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/?jsonrpc=2.0&id=1&method=secret&params=%5B%5D")
        .header("authorization", &header)
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, _, resp_body) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&resp_body).expect("json body");
    assert_eq!(error_code(&body), Some(-32600));
    assert_eq!(protected_calls.load(Ordering::SeqCst), 1);

    // Credentials are configured, so a missing header is challenged.
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header(CONTENT_LENGTH, body_bytes.len())
        .body(axum::body::Body::from(body_bytes))
        .expect("request");
    let (status, headers, _) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.get(WWW_AUTHENTICATE).is_some());
    assert_eq!(protected_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_password_authenticates_public_methods_but_not_protected_ones() {
    let public_calls = Arc::new(AtomicUsize::new(0));
    let protected_calls = Arc::new(AtomicUsize::new(0));
    let server = build_server_with_protected_counter(
        Arc::clone(&public_calls),
        Arc::clone(&protected_calls),
    );
    let auth = BasicAuth::from_settings(&RpcServerConfig {
        rpc_user: "testuser".to_string(),
        rpc_pass: String::new().into(),
        ..Default::default()
    })
    .expect("a non-blank username still enables global authentication");
    let routes = routes_for(&server, Some(auth));
    let header = basic_header("testuser", "");

    // Global authentication is unchanged: the empty password is accepted for
    // public methods and a missing header is challenged.
    let ping_body = r#"{"jsonrpc": "2.0", "method": "ping", "params": [], "id": 1}"#;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("authorization", &header)
        .header(CONTENT_LENGTH, ping_body.len())
        .body(axum::body::Body::from(ping_body))
        .expect("request");
    let (status, _, _) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(public_calls.load(Ordering::SeqCst), 1);

    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header(CONTENT_LENGTH, ping_body.len())
        .body(axum::body::Body::from(ping_body))
        .expect("request");
    let (status, headers, _) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.get(WWW_AUTHENTICATE).is_some());

    // An empty password is not a secret, so it cannot unlock protected
    // methods; the client already authenticated, so no challenge is sent.
    let secret_body = r#"{"jsonrpc": "2.0", "method": "secret", "params": [], "id": 1}"#;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("authorization", &header)
        .header(CONTENT_LENGTH, secret_body.len())
        .body(axum::body::Body::from(secret_body))
        .expect("request");
    let (status, headers, resp_body) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.get(WWW_AUTHENTICATE).is_none());
    let body: Value = serde_json::from_slice(&resp_body).expect("json body");
    assert_eq!(error_code(&body), Some(ACCESS_DENIED));

    assert_eq!(public_calls.load(Ordering::SeqCst), 1);
    assert_eq!(protected_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_rejects_invalid_auth_header() {
    let auth = Arc::new(Some(BasicAuth {
        user: b"testuser".to_vec(),
        pass: b"testpass".to_vec(),
    }));
    let (_server, filters) = build_filters_with_auth(auth, false);
    let body = br#"{"jsonrpc": "2.0", "method": "getblockcount", "params": [], "id": 1}"#;

    let header = format!("Basic {}", Base64::encode("testuser:wrongpass"));
    let (response, unauthorized) = process_body(&filters, Some(&header), body, None);
    assert!(unauthorized);

    let response = response.expect("response");
    let error = response
        .get("error")
        .and_then(Value::as_object)
        .expect("error object");
    assert_eq!(
        error.get("code").and_then(Value::as_i64),
        Some(RpcError::access_denied().code() as i64)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_rejects_missing_auth_header() {
    let auth = Arc::new(Some(BasicAuth {
        user: b"testuser".to_vec(),
        pass: b"testpass".to_vec(),
    }));
    let (_server, filters) = build_filters_with_auth(auth, false);
    let body = br#"{"jsonrpc": "2.0", "method": "getblockcount", "params": [], "id": 1}"#;

    let (response, unauthorized) = process_body(&filters, None, body, None);
    assert!(unauthorized);

    let response = response.expect("response");
    let error = response
        .get("error")
        .and_then(Value::as_object)
        .expect("error object");
    assert_eq!(
        error.get("code").and_then(Value::as_i64),
        Some(RpcError::access_denied().code() as i64)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_accepts_valid_auth_header() {
    let auth = Arc::new(Some(BasicAuth {
        user: b"testuser".to_vec(),
        pass: b"testpass".to_vec(),
    }));
    let (_server, filters) = build_filters_with_auth(auth, false);
    let body = br#"{"jsonrpc": "2.0", "method": "getblockcount", "params": [], "id": 1}"#;

    let header = format!("Basic {}", Base64::encode("testuser:testpass"));
    let (response, unauthorized) = process_body(&filters, Some(&header), body, None);
    assert!(!unauthorized);

    let response = response.expect("response");
    let obj = response.as_object().expect("response object");
    assert!(obj.get("error").is_none());
    assert!(obj.get("result").is_some());
    assert_eq!(obj.get("id").and_then(Value::as_i64), Some(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_returns_internal_error_on_panic() {
    let (_server, filters) = build_filters_with_panic_handler();
    let body = br#"{"jsonrpc": "2.0", "method": "panic", "params": [], "id": 1}"#;

    let (response, unauthorized) = process_body(&filters, None, body, None);
    assert!(!unauthorized);

    let response = response.expect("response");
    let error = response
        .get("error")
        .and_then(Value::as_object)
        .expect("error object");
    assert_eq!(
        error.get("code").and_then(Value::as_i64),
        Some(RpcError::internal_server_error().code() as i64)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_treats_null_params_as_empty_array() {
    let (_server, filters) = build_filters_with_handlers();
    let body = br#"{"jsonrpc":"2.0","method":"getblockcount","params":null,"id":1}"#;
    let (response, unauthorized) = process_body(&filters, None, body, None);
    assert!(!unauthorized);
    let response = response.expect("response");
    assert!(
        response.get("result").is_some(),
        "params: null must succeed like params: [], got {response}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthenticated_unknown_method_returns_access_denied_before_method_lookup() {
    let auth = Arc::new(Some(test_credentials()));
    let (_server, filters) = build_filters_with_auth(auth, false);
    let body = br#"{"jsonrpc":"2.0","method":"doesnotexist","params":[],"id":1}"#;

    for header in [None, Some(basic_header("testuser", "wrong"))] {
        let (response, unauthorized) = process_body(&filters, header.as_deref(), body, None);
        assert!(unauthorized, "HTTP 401 must precede -32601 method lookup");
        assert_eq!(
            error_code(&response.expect("response")),
            Some(ACCESS_DENIED)
        );
    }

    let valid = basic_header("testuser", "testpass");
    let (response, unauthorized) = process_body(&filters, Some(&valid), body, None);
    assert!(!unauthorized);
    assert_eq!(
        error_code(&response.expect("response")),
        Some(RpcError::method_not_found().code() as i64)
    );
}
