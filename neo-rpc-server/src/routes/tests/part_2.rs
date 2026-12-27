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

#[tokio::test(flavor = "multi_thread")]
async fn exchange_rest_v1_routes_work_without_experimental_rpc_and_enforce_auth() {
    let system = test_system();
    let settings = RpcServerConfig {
        rpc_user: "testuser".to_string(),
        rpc_pass: "testpass".to_string().into(),
        enable_experimental_methods: false,
        ..Default::default()
    };
    let server = Arc::new(RwLock::new(RpcServer::new(system, settings)));
    let routes = routes_for(&server, Some(test_credentials()));
    let tx_hash = neo_primitives::UInt256::from([0x44; 32]);

    // Unauthenticated call is rejected with HTTP 401.
    let unauth_req = axum::http::Request::builder()
        .method("GET")
        .uri(format!("/api/v1/transactions/{tx_hash}/status"))
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, headers, _) = send_test_request(&routes, unauth_req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.get(WWW_AUTHENTICATE).is_some());

    // Authenticated call succeeds even when enable_experimental_methods = false.
    let auth_req = axum::http::Request::builder()
        .method("GET")
        .uri(format!("/api/v1/transactions/{tx_hash}/status"))
        .header("authorization", basic_header("testuser", "testpass"))
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, _, body) = send_test_request(&routes, auth_req).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(parsed["result"]["status"], "not_found");
    assert_eq!(parsed["result"]["txid"], tx_hash.to_string());

    // Block transfers fails closed cleanly when ApplicationLogs service is absent.
    let transfers_req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/blocks/0/transfers")
        .header("authorization", basic_header("testuser", "testpass"))
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, _, body) = send_test_request(&routes, transfers_req).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(
        error_code(&parsed),
        Some(RpcError::method_not_found().code() as i64)
    );

    // Fee oracle works without experimental RPC enabled.
    let fees_req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/fees")
        .header("authorization", basic_header("testuser", "testpass"))
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, _, body) = send_test_request(&routes, fees_req).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(parsed["result"]["current_height"], 0);
    assert!(parsed["result"]["fee_per_byte"].as_i64().unwrap() > 0);

    // Block transfer range route parses query params and enforces span cap.
    let range_req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/blocks/transfers?from=0&to=100")
        .header("authorization", basic_header("testuser", "testpass"))
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, _, body) = send_test_request(&routes, range_req).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(
        error_code(&parsed),
        Some(RpcError::invalid_params().code() as i64)
    );

    // Batch balance reconcile route parses POST JSON body and validates empty input.
    let reconcile_body = r#"{"addresses":[]}"#;
    let reconcile_req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/reconcile/balances")
        .header("authorization", basic_header("testuser", "testpass"))
        .header(CONTENT_LENGTH, reconcile_body.len())
        .body(axum::body::Body::from(reconcile_body))
        .expect("request");
    let (status, headers, body) = send_test_request(&routes, reconcile_req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(axum::http::header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        headers
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(headers.get("x-request-id").is_some());
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(
        error_code(&parsed),
        Some(RpcError::invalid_params().code() as i64)
    );

    // POST /api/v1/reconcile/balances without Content-Length fails with 411.
    let no_len_req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/reconcile/balances")
        .header("authorization", basic_header("testuser", "testpass"))
        .body(axum::body::Body::from(reconcile_body))
        .expect("request");
    let (status, _, _) = send_test_request(&routes, no_len_req).await;
    assert_eq!(status, StatusCode::LENGTH_REQUIRED);

    // Malformed URL encoding in query string fails explicitly with -32602.
    let bad_query_req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/blocks/transfers?from=%ZZ&to=1")
        .header("authorization", basic_header("testuser", "testpass"))
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, _, body) = send_test_request(&routes, bad_query_req).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(
        error_code(&parsed),
        Some(RpcError::invalid_params().code() as i64)
    );

    // POST /api/v1/transactions/validate rejects missing Content-Length with 411
    // and executes read-only dry-run validation when properly framed.
    let mut sample_tx = neo_protocol::payloads::transaction::Transaction::new();
    sample_tx.set_valid_until_block(100);
    sample_tx.set_system_fee(1_000_000);
    sample_tx.set_signers(vec![neo_protocol::payloads::signer::Signer::new(
        neo_primitives::UInt160::from([0x11; 20]),
        neo_primitives::WitnessScope::CALLED_BY_ENTRY,
    )]);
    sample_tx.set_witnesses(vec![neo_protocol::payloads::witness::Witness::new()]);
    sample_tx.set_script(vec![neo_vm::OpCode::PUSH1 as u8]);
    let tx_b64 = neo_cryptography::Base64::encode(sample_tx.to_bytes());
    let validate_body = serde_json::json!({ "tx": tx_b64, "simulate": true }).to_string();

    let validate_no_len = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/transactions/validate")
        .header("authorization", basic_header("testuser", "testpass"))
        .body(axum::body::Body::from(validate_body.clone()))
        .expect("request");
    let (status, _, _) = send_test_request(&routes, validate_no_len).await;
    assert_eq!(status, StatusCode::LENGTH_REQUIRED);

    let validate_req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/transactions/validate")
        .header("authorization", basic_header("testuser", "testpass"))
        .header(CONTENT_LENGTH, validate_body.len())
        .body(axum::body::Body::from(validate_body))
        .expect("request");
    let (status, _, body) = send_test_request(&routes, validate_req).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(parsed["result"]["txid"], sample_tx.hash().to_string());
    assert_eq!(parsed["result"]["simulation"]["vmstate"], "HALT");
    assert_eq!(parsed["result"]["already_in_mempool"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_receipt_is_read_only_and_shares_status_access_rules() {
    let system = test_system();
    let hash = neo_primitives::UInt256::from([0x47; 32]);
    // A status query would prune this expired registration. A receipt read must not.
    system.track_local_transaction(hash, 0);
    let config = RpcServerConfig {
        enable_experimental_methods: false,
        ..Default::default()
    };
    let server = Arc::new(RwLock::new(RpcServer::new(system.clone(), config)));
    let routes = routes_for(&server, Some(test_credentials()));
    let path = format!("/api/v1/transactions/{hash}/receipt");
    let unauthenticated = axum::http::Request::get(path.as_str())
        .body(axum::body::Body::empty())
        .unwrap();
    let (status, headers, _) = send_test_request(&routes, unauthenticated).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.contains_key(WWW_AUTHENTICATE));

    let get = |path: &str| {
        axum::http::Request::get(path)
            .header(AUTHORIZATION, basic_header("testuser", "testpass"))
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let (status, _, body) = send_test_request(&routes, get(&path)).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body).unwrap();
    let result = &response["result"];
    assert_eq!(result["status"], "not_found", "{response}");
    assert_eq!(result["txid"], hash.to_string());
    assert_eq!(result["current_height"], 0);
    assert_eq!(result["confirmations"], 0);
    assert_eq!(result["execution_evidence"], "unknown");
    assert!(result["vmstate"].is_null());
    assert!(result.get("tracked_for_rebroadcast").is_none());
    assert!(system.is_local_transaction_tracked(&hash));

    // Compact history can retain an inclusion height without the block body.
    {
        let ledger = neo_execution::LedgerContract::new();
        let mut store = system.context().store_snapshot_cache();
        let (key, record) = ledger.encode_transaction_hash_only_entry(&hash, 1).unwrap();
        store.add(key, record);
        let tip = neo_primitives::UInt256::from([2; 32]);
        ledger
            .set_current_block_state(store.data_cache(), &tip, 2)
            .unwrap();
        store.try_commit().unwrap();
    }
    system.track_local_transaction(hash, 100);
    let (status, _, body) = send_test_request(&routes, get(&path)).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body).unwrap();
    let result = &response["result"];
    assert_eq!(result["status"], "confirmed", "{response}");
    assert_eq!(result["txid"], hash.to_string());
    assert_eq!(result["blockindex"], 1);
    assert_eq!(result["current_height"], 2);
    assert_eq!(result["confirmations"], 2);
    assert_eq!(result["transaction_available"], false);
    assert_eq!(result["execution_evidence"], "unknown");
    assert!(result["blockhash"].is_null() && result["blocktime"].is_null());
    assert!(result["vmstate"].is_null());
    assert!(system.is_local_transaction_tracked(&hash));

    let (_, _, body) =
        send_test_request(&routes, get("/api/v1/transactions/invalid/receipt")).await;
    assert_eq!(
        error_code(&serde_json::from_slice(&body).unwrap()),
        Some(i64::from(RpcError::invalid_params().code()))
    );

    let mut filters = filters_for(&server, Some(test_credentials()));
    Arc::make_mut(&mut filters.disabled).insert("experimental_gettransactionstatus".to_owned());
    let disabled = attach_rest_v1_routes(Router::new(), filters);
    let (_, _, body) = send_test_request(&disabled, get(&path)).await;
    assert_eq!(
        error_code(&serde_json::from_slice(&body).unwrap()),
        Some(ACCESS_DENIED)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_json_rpc_validation_requires_opt_in_and_matches_rest() {
    use neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;

    const METHOD: &str = "experimental_validaterawtransaction";
    let system = test_system();
    let key = KeyPair::from_private_key(&[7; 32]).unwrap();
    let mut store = system.context().store_snapshot_cache();
    crate::test_support::mint_gas(
        &mut store,
        system.settings(),
        key.get_script_hash(),
        150_000_000.into(),
    );
    store.try_commit().unwrap();
    let tx = build_signed_transaction(system.settings(), &key, 1, 1_000_000);
    let encoded = Base64::encode(tx.to_bytes());
    let auth = basic_header("testuser", "testpass");
    assert_eq!(RateLimitTier::from_method(METHOD), RateLimitTier::Expensive);
    assert!(handlers::is_heavy_rpc_method(METHOD));

    for enabled in [false, true] {
        let config = RpcServerConfig {
            enable_experimental_methods: enabled,
            ..Default::default()
        };
        let mut rpc = RpcServer::new(system.clone(), config);
        // Embedded servers can install the whole handler list without the node's filter.
        rpc.register_handlers(RpcServerBlockchain::register_handlers());
        let server = Arc::new(RwLock::new(rpc));
        let mut filters = filters_for(&server, Some(test_credentials()));
        let request = |params: Value| {
            serde_json::to_vec(&json!({"jsonrpc":"2.0","method":METHOD,"id":71,"params":params}))
                .unwrap()
        };
        let (denied, unauthorized) = process_body(&filters, None, &request(json!([encoded])), None);
        assert!(unauthorized);
        assert_eq!(error_code(&denied.unwrap()), Some(ACCESS_DENIED));
        let call = |filters: &RpcFilters, params| {
            let (body, unauthorized) = process_body(filters, Some(&auth), &request(params), None);
            assert!(!unauthorized);
            let body = body.unwrap();
            assert_eq!(body["id"], 71);
            body
        };
        let response = call(&filters, json!([encoded]));
        if !enabled {
            assert_eq!(
                error_code(&response),
                Some(i64::from(RpcError::method_not_found().code()))
            );
            continue;
        }
        assert_eq!(response["result"]["valid"], true, "{response}");
        assert_eq!(response["result"]["txid"], tx.hash().to_string());
        assert_eq!(response["result"]["simulation"]["vmstate"], "HALT");
        let rest_body = json!({"tx":encoded,"simulate":true}).to_string();
        let req = axum::http::Request::post("/api/v1/transactions/validate")
            .header(AUTHORIZATION, auth.as_str())
            .header(CONTENT_LENGTH, rest_body.len())
            .body(axum::body::Body::from(rest_body))
            .unwrap();
        let routes = routes_for(&server, Some(test_credentials()));
        let (status, _, body) = send_test_request(&routes, req).await;
        assert_eq!(status, StatusCode::OK);
        let rest: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(response["result"], rest["result"]);
        let skipped = call(&filters, json!([encoded, false]));
        assert_eq!(skipped["result"]["valid"], true);
        assert!(skipped["result"]["simulation"].is_null());
        let oversized = Base64::encode(vec![0; MAX_TRANSACTION_SIZE + 1]);
        for (params, expected) in [
            (json!([encoded, 1]), RpcError::invalid_params()),
            (json!(["invalid!"]), RpcError::invalid_params()),
            (json!([oversized]), RpcError::invalid_size()),
        ] {
            assert_eq!(
                error_code(&call(&filters, params)),
                Some(i64::from(expected.code()))
            );
        }
        Arc::make_mut(&mut filters.disabled).insert(METHOD.to_owned());
        assert_eq!(
            error_code(&call(&filters, json!([encoded]))),
            Some(ACCESS_DENIED)
        );
    }
    assert_eq!(system.mempool().lock().count(), 0);
    assert_eq!(system.tracked_local_tx_count(), 0);
}
