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

#[test]
fn per_method_rate_limiting_blocks_expensive_methods() {
    use std::net::IpAddr;

    let config = RateLimitConfig {
        max_rps: 100,
        burst: 100,
    };
    let limiter = Arc::new(GovernorRateLimiter::new(config.clone()));
    let ip: IpAddr = "127.0.0.1".parse().unwrap();

    assert_eq!(
        RateLimitTier::from_method("invokefunction"),
        RateLimitTier::Expensive
    );
    assert_eq!(
        RateLimitTier::from_method("sendrawtransaction"),
        RateLimitTier::Write
    );
    assert_eq!(
        RateLimitTier::from_method("getblockcount"),
        RateLimitTier::Cheap
    );

    let expensive_config = limiter.tier_config(RateLimitTier::Expensive).unwrap();
    assert!(expensive_config.max_rps < config.max_rps);

    let result = limiter.check_for_method(ip, "invokefunction");
    assert!(result.is_allowed());
}

#[test]
fn rate_limit_check_result_is_handled_properly() {
    let allowed = RateLimitCheckResult::Allowed;
    let blocked = RateLimitCheckResult::Blocked;
    let disabled = RateLimitCheckResult::Disabled;

    assert!(allowed.is_allowed());
    assert!(!allowed.is_blocked());

    assert!(!blocked.is_allowed());
    assert!(blocked.is_blocked());

    assert!(disabled.is_allowed());
    assert!(!disabled.is_blocked());
}

#[test]
fn verify_basic_auth_accepts_valid_credentials() {
    let auth = BasicAuth {
        user: b"testuser".to_vec(),
        pass: b"testpass".to_vec(),
    };
    let header = format!("Basic {}", Base64::encode("testuser:testpass"));
    assert!(verify_basic_auth(Some(&header), &auth));
}

#[test]
fn verify_basic_auth_rejects_invalid_credentials() {
    let auth = BasicAuth {
        user: b"testuser".to_vec(),
        pass: b"testpass".to_vec(),
    };
    let wrong_user = format!("Basic {}", Base64::encode("wrong:testpass"));
    let wrong_pass = format!("Basic {}", Base64::encode("testuser:wrong"));
    let wrong_scheme = format!("Bearer {}", Base64::encode("testuser:testpass"));

    assert!(!verify_basic_auth(Some(&wrong_user), &auth));
    assert!(!verify_basic_auth(Some(&wrong_pass), &auth));
    assert!(!verify_basic_auth(Some(&wrong_scheme), &auth));
    assert!(!verify_basic_auth(None, &auth));
}

#[tokio::test]
async fn cors_echoes_matching_origin_from_allowlist() {
    let settings = RpcServerConfig {
        enable_cors: true,
        allow_origins: vec!["https://a.example".into(), "https://b.example".into()],
        ..Default::default()
    };

    let routes = build_test_routes(settings);

    let req = axum::http::Request::builder()
        .method("OPTIONS")
        .uri("/")
        .header("origin", "https://b.example")
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, headers, _) = send_test_request(&routes, req).await;

    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        headers
            .get(ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://b.example")
    );
    assert_eq!(
        headers.get(VARY).and_then(|v| v.to_str().ok()),
        Some("origin")
    );
    assert_eq!(
        headers
            .get(ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|v| v.to_str().ok()),
        Some("content-type, authorization")
    );
}

#[tokio::test]
async fn cors_omits_allow_origin_for_disallowed_origin() {
    let settings = RpcServerConfig {
        enable_cors: true,
        allow_origins: vec!["https://a.example".into()],
        ..Default::default()
    };

    let routes = build_test_routes(settings);

    let req = axum::http::Request::builder()
        .method("OPTIONS")
        .uri("/")
        .header("origin", "https://b.example")
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, headers, _) = send_test_request(&routes, req).await;

    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(headers.get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    assert_eq!(
        headers.get(VARY).and_then(|v| v.to_str().ok()),
        Some("origin")
    );
    assert_eq!(
        headers
            .get(ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|v| v.to_str().ok()),
        Some("content-type, authorization")
    );
}

#[tokio::test]
async fn cors_wildcard_allows_any_origin() {
    let settings = RpcServerConfig {
        enable_cors: true,
        allow_origins: Vec::new(),
        ..Default::default()
    };

    let routes = build_test_routes(settings);

    let req = axum::http::Request::builder()
        .method("OPTIONS")
        .uri("/")
        .header("origin", "https://whatever.example")
        .body(axum::body::Body::empty())
        .expect("request");
    let (status, headers, _) = send_test_request(&routes, req).await;

    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        headers
            .get(ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    assert!(headers.get(VARY).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_rejects_malformed_json() {
    let (_server, filters) = build_filters_with_handlers();
    let (response, unauthorized) = process_body(&filters, None, b"{ invalid json", None);
    assert!(!unauthorized);

    let response = response.expect("response");
    let error = response
        .get("error")
        .and_then(Value::as_object)
        .expect("error object");
    let code = error.get("code").and_then(Value::as_i64).expect("code");
    assert_eq!(code, RpcError::bad_request().code() as i64);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_rejects_empty_batch() {
    let (_server, filters) = build_filters_with_handlers();
    let (response, unauthorized) = process_body(&filters, None, b"[]", None);
    assert!(!unauthorized);

    let response = response.expect("response");
    let error = response
        .get("error")
        .and_then(Value::as_object)
        .expect("error object");
    let code = error.get("code").and_then(Value::as_i64).expect("code");
    assert_eq!(code, RpcError::invalid_request().code() as i64);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_charges_the_standard_tier_for_batches_no_entry_of_which_runs() {
    let (_server, mut filters) = build_filters_with_handlers();
    filters.rate_limiter = Some(Arc::new(GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 1,
        burst: 2,
    })));
    filters.max_batch_size = 2;
    let client_ip = "127.0.0.1".parse().expect("client IP");
    let code = |body: &[u8]| {
        let (response, unauthorized) = process_body(&filters, None, body, Some(client_ip));
        assert!(!unauthorized);
        let response = response.expect("response");
        response
            .get("error")
            .and_then(Value::as_object)
            .expect("error object")
            .get("code")
            .and_then(Value::as_i64)
            .expect("code")
    };

    // An empty batch, then one over the limit: two charges, both allowed.
    assert_eq!(code(b"[]"), RpcError::invalid_request().code() as i64);
    assert_eq!(
        code(b"[1, 2, 3]"),
        RpcError::invalid_request().code() as i64
    );
    // The burst is spent: the third charge is refused.
    assert_eq!(code(b"[]"), RpcError::too_many_requests().code() as i64);

    // An entry that is not a request is charged the same way, one by one.
    let (response, _) = process_body(&filters, None, b"[1, 2]", Some(client_ip));
    let response = response.expect("response");
    let batch = response.as_array().expect("batch array");
    assert_eq!(batch.len(), 2);
    let refused = RpcError::too_many_requests().code() as i64;
    for entry in batch {
        assert_eq!(
            entry
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_i64),
            Some(refused)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_mixed_batch() {
    let (_server, filters) = build_filters_with_handlers();
    let body = br#"[
        {"jsonrpc": "2.0", "method": "getblockcount", "params": [], "id": 1},
        {"jsonrpc": "2.0", "method": "nonexistentmethod", "params": [], "id": 2},
        {"jsonrpc": "2.0", "method": "getblock", "params": ["invalid_index"], "id": 3},
        {"jsonrpc": "2.0", "method": "getversion", "id": 4}
    ]"#;

    let (response, unauthorized) = process_body(&filters, None, body, None);
    assert!(!unauthorized);

    let response = response.expect("response");
    let batch = response.as_array().expect("batch array");
    assert_eq!(batch.len(), 4);

    let first = batch[0].as_object().expect("first response");
    assert!(first.get("error").is_none());
    assert!(first.get("result").is_some());
    assert_eq!(first.get("id").and_then(Value::as_i64), Some(1));

    let second = batch[1].as_object().expect("second response");
    let second_error = second
        .get("error")
        .and_then(Value::as_object)
        .expect("second error");
    assert_eq!(
        second_error.get("code").and_then(Value::as_i64),
        Some(RpcError::method_not_found().code() as i64)
    );
    assert_eq!(second.get("id").and_then(Value::as_i64), Some(2));

    let third = batch[2].as_object().expect("third response");
    let third_error = third
        .get("error")
        .and_then(Value::as_object)
        .expect("third error");
    assert_eq!(
        third_error.get("code").and_then(Value::as_i64),
        Some(RpcError::invalid_params().code() as i64)
    );
    assert_eq!(third.get("id").and_then(Value::as_i64), Some(3));

    let fourth = batch[3].as_object().expect("fourth response");
    assert!(fourth.get("error").is_none());
    assert!(fourth.get("result").is_some());
    assert_eq!(fourth.get("id").and_then(Value::as_i64), Some(4));
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_skips_notifications_but_executes_explicit_ids() {
    let invocations = Arc::new(AtomicUsize::new(0));
    let (_server, filters) = build_filters_with_counting_handler(Arc::clone(&invocations));
    let body = br#"{"jsonrpc": "2.0", "method": "ping", "params": []}"#;

    let (response, unauthorized) = process_body(&filters, None, body, None);

    assert!(!unauthorized);
    assert!(response.is_none());
    assert_eq!(invocations.load(Ordering::SeqCst), 0);

    let batch = br#"[
        {"method":"ping"},
        {"method":"ping","id":null},
        {"method":"ping","id":0},
        {"method":"ping","id":false},
        {"method":"ping","id":""}
    ]"#;
    let (response, unauthorized) = process_body(&filters, None, batch, None);
    assert!(!unauthorized);
    let response = response.unwrap();
    let ids: Vec<_> = response
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.get("id").unwrap())
        .collect();
    assert_eq!(json!(ids), json!([null, 0, false, ""]));
    assert_eq!(invocations.load(Ordering::SeqCst), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_authenticates_notifications_without_json_response() {
    let invocations = Arc::new(AtomicUsize::new(0));
    let (_server, mut filters) = build_filters_with_counting_handler(Arc::clone(&invocations));
    filters.auth = Arc::new(Some(BasicAuth {
        user: b"testuser".to_vec(),
        pass: b"testpass".to_vec(),
    }));
    let body = br#"{"jsonrpc": "2.0", "method": "ping", "params": []}"#;

    let (response, unauthorized) = process_body(&filters, None, body, None);
    assert!(unauthorized);
    assert!(response.is_none());
    assert_eq!(invocations.load(Ordering::SeqCst), 0);

    let header = format!("Basic {}", Base64::encode("testuser:testpass"));
    let (response, unauthorized) = process_body(&filters, Some(&header), body, None);
    assert!(!unauthorized);
    assert!(response.is_none());
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_applies_method_rate_limit_to_notifications() {
    let invocations = Arc::new(AtomicUsize::new(0));
    let (_server, mut filters) = build_filters_with_counting_handler(Arc::clone(&invocations));
    filters.rate_limiter = Some(Arc::new(GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 1,
        burst: 1,
    })));
    let client_ip = "127.0.0.1".parse().expect("client IP");
    let body = br#"{"jsonrpc": "2.0", "method": "ping", "params": []}"#;

    for _ in 0..2 {
        let (response, unauthorized) = process_body(&filters, None, body, Some(client_ip));
        assert!(!unauthorized);
        assert!(response.is_none());
    }

    // Both cheap-tier tokens were charged even though neither callback ran.
    let body = br#"{"jsonrpc":"2.0","method":"ping","id":null}"#;
    let (response, unauthorized) = process_body(&filters, None, body, Some(client_ip));
    assert!(!unauthorized);
    assert_eq!(
        response.unwrap()["error"]["code"],
        RpcError::too_many_requests().code()
    );
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_reports_already_exists_for_sendrawtransaction() {
    let (server, filters) = build_filters_with_handlers();
    let settings = ProtocolSettings::default();
    let keypair = KeyPair::from_private_key(&[0x55u8; 32]).expect("keypair");
    let tx = build_signed_transaction(&settings, &keypair, 2, 0);
    let mut store = server.read().system().context().store_snapshot_cache();
    persist_transaction_record(&mut store, &tx, 1);

    let payload = Base64::encode(tx.to_bytes());
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "sendrawtransaction",
        "params": [payload],
    });
    let body = serde_json::to_vec(&request).expect("serialize body");
    let (response, unauthorized) =
        tokio::task::block_in_place(|| process_body(&filters, None, &body, None));
    assert!(!unauthorized);

    let response = response.expect("response");
    let error = response
        .get("error")
        .and_then(Value::as_object)
        .expect("error object");
    assert_eq!(
        error.get("code").and_then(Value::as_i64),
        Some(RpcError::already_exists().code() as i64)
    );
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(message.contains(RpcError::already_exists().message()));
}

#[test]
fn access_denied_code_matches_rpc_error() {
    assert_eq!(RpcError::access_denied().code() as i64, ACCESS_DENIED);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_body_denies_wallet_method_without_auth_config() {
    let (_server, filters) = build_filters_with_auth(Arc::new(None), true);
    let body = br#"{"jsonrpc": "2.0", "method": "getnewaddress", "params": [], "id": 1}"#;

    let (response, unauthorized) = process_body(&filters, None, body, None);
    assert!(unauthorized);

    let response = response.expect("response");
    assert_eq!(response.get("id").and_then(Value::as_i64), Some(1));
    // Denied by the dispatcher, not by the wallet handler's own
    // "no opened wallet" check.
    assert_eq!(error_code(&response), Some(ACCESS_DENIED));
}

#[tokio::test(flavor = "multi_thread")]
async fn every_wallet_method_is_denied_without_auth_config() {
    let (_server, filters) = build_filters_with_auth(Arc::new(None), true);
    let handlers = crate::rpc_server_wallet::RpcServerWallet::register_handlers();
    let protected_methods = handlers
        .iter()
        .filter(|handler| handler.descriptor().requires_auth())
        .map(|handler| handler.descriptor().name.clone())
        .collect::<Vec<_>>();
    let public_methods = handlers
        .iter()
        .filter(|handler| !handler.descriptor().requires_auth())
        .map(|handler| handler.descriptor().name.clone())
        .collect::<Vec<_>>();
    assert_eq!(protected_methods.len(), 18);
    assert_eq!(
        public_methods,
        vec!["calculatenetworkfee".to_string(), "verifymsg".to_string()]
    );
    for name in [
        "dumpprivkey",
        "sendtoaddress",
        "openwallet",
        "experimental_agentpolicyregister",
        "experimental_agentpolicyrevoke",
        "experimental_agentpolicyevaluate",
        "experimental_agentpolicyaudit",
    ] {
        assert!(
            protected_methods.iter().any(|method| method == name),
            "{name}"
        );
    }

    for method in protected_methods {
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "method": method, "params": [], "id": 1,
        }))
        .expect("body");
        let (response, unauthorized) = process_body(&filters, None, &body, None);
        assert!(unauthorized, "{method}");
        assert_eq!(
            error_code(&response.expect("response")),
            Some(ACCESS_DENIED),
            "{method}"
        );
    }

    // `calculatenetworkfee` is public/stateless even without auth credentials configured.
    let fee_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "method": "calculatenetworkfee", "params": [], "id": 1,
    }))
    .expect("fee_body");
    let (response, unauthorized) = process_body(&filters, None, &fee_body, None);
    assert!(!unauthorized);
    assert_ne!(
        error_code(&response.expect("fee_response")),
        Some(ACCESS_DENIED)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_auth_reject_and_bad_rest_query_charge_rate_limiter() {
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    let (_server, mut filters) = build_filters_with_auth(Arc::new(None), true);
    filters.rate_limiter = Some(Arc::new(GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 1,
        burst: 1,
    })));
    let peer: SocketAddr = "198.51.100.7:1234".parse().unwrap();

    // First GET on an auth-required method consumes the single token.
    let resp1 = handlers::handle_get_request(
        filters.clone(),
        Some(peer),
        None,
        None,
        "jsonrpc=2.0&method=openwallet&id=1&params=%5B%5D".to_string(),
        4096,
    )
    .await;
    let body1: Value =
        serde_json::from_slice(&axum::body::to_bytes(resp1.into_body(), 4096).await.unwrap())
            .unwrap();
    assert_eq!(
        error_code(&body1),
        Some(RpcError::invalid_request().code() as i64)
    );

    // Second GET hits the rate limiter.
    let resp2 = handlers::handle_get_request(
        filters.clone(),
        Some(peer),
        None,
        None,
        "jsonrpc=2.0&method=openwallet&id=2&params=%5B%5D".to_string(),
        4096,
    )
    .await;
    let body2: Value =
        serde_json::from_slice(&axum::body::to_bytes(resp2.into_body(), 4096).await.unwrap())
            .unwrap();
    assert_eq!(
        error_code(&body2),
        Some(RpcError::too_many_requests().code() as i64)
    );

    // Malformed REST query charges the limiter for a fresh peer.
    let app = attach_rest_v1_routes(Router::new(), filters);
    let peer2: SocketAddr = "198.51.100.8:1234".parse().unwrap();
    let req = |uri: &str| {
        let mut r = HttpRequest::builder().uri(uri).body(Body::empty()).unwrap();
        r.extensions_mut().insert(peer2);
        r
    };
    let r1 = app
        .clone()
        .oneshot(req("/api/v1/blocks/transfers?from=1&from=2"))
        .await
        .unwrap();
    let j1: Value =
        serde_json::from_slice(&axum::body::to_bytes(r1.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        error_code(&j1),
        Some(RpcError::invalid_params().code() as i64)
    );

    let r2 = app
        .clone()
        .oneshot(req("/api/v1/blocks/transfers?from=1&from=2"))
        .await
        .unwrap();
    let j2: Value =
        serde_json::from_slice(&axum::body::to_bytes(r2.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        error_code(&j2),
        Some(RpcError::too_many_requests().code() as i64)
    );

    // Over-depth POST /api/v1/reconcile/balances charges the limiter for a fresh peer.
    let peer3: SocketAddr = "198.51.100.9:1234".parse().unwrap();
    let deep = format!("{}{}", "[".repeat(35), "]".repeat(35));
    let post_deep = || {
        let mut r = HttpRequest::builder()
            .method("POST")
            .uri("/api/v1/reconcile/balances")
            .header(axum::http::header::CONTENT_LENGTH, deep.len().to_string())
            .body(Body::from(deep.clone()))
            .unwrap();
        r.extensions_mut().insert(peer3);
        r
    };
    let d1 = app.clone().oneshot(post_deep()).await.unwrap();
    let dj1: Value =
        serde_json::from_slice(&axum::body::to_bytes(d1.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        error_code(&dj1),
        Some(RpcError::invalid_params().code() as i64)
    );
    let d2 = app.oneshot(post_deep()).await.unwrap();
    let dj2: Value =
        serde_json::from_slice(&axum::body::to_bytes(d2.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        error_code(&dj2),
        Some(RpcError::too_many_requests().code() as i64)
    );
}
