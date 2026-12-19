#![allow(dead_code, unused_imports)]
use super::cors::verify_basic_auth;
use super::handlers::process_body;
use super::*;
use crate::middleware::{RateLimitCheckResult, RateLimitTier};
use crate::rpc_method_attribute::RpcMethodDescriptor;
use crate::rpc_server::RpcHandler;
use crate::rpc_server_blockchain::RpcServerBlockchain;
use crate::rpc_server_node::RpcServerNode;
use crate::rpc_server_settings::RpcServerConfig;
use axum::http::header::{ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_ORIGIN, VARY};
use neo_cryptography::Base64;
use neo_protocol::ProtocolSettings;
use neo_wallets::KeyPair;
use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

use crate::test_support::{build_signed_transaction, persist_transaction_record, test_system};

async fn send_test_request(
    routes: &Router,
    req: axum::http::Request<axum::body::Body>,
) -> (StatusCode, axum::http::HeaderMap, bytes::Bytes) {
    let resp = routes.clone().oneshot(req).await.expect("router response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("response body");
    (status, headers, body)
}

fn build_test_routes(settings: RpcServerConfig) -> Router {
    let handle: Weak<RwLock<RpcServer>> = Weak::new();
    let disabled: Arc<HashSet<String>> = Arc::new(HashSet::new());
    let auth: Arc<Option<BasicAuth>> = Arc::new(None);
    let rate_limiter = build_rate_limiter(&settings);
    build_rpc_routes(handle, disabled, auth, settings, rate_limiter)
}

fn build_filters_with_handlers() -> (Arc<RwLock<RpcServer>>, RpcFilters) {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(RpcServerNode::register_handlers());

    let server = Arc::new(RwLock::new(server));
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(None),
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    };
    (server, filters)
}

fn build_filters_with_panic_handler() -> (Arc<RwLock<RpcServer>>, RpcFilters) {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(vec![RpcHandler::new(
        RpcMethodDescriptor::new("panic"),
        Arc::new(|_, _| panic!("boom")),
    )]);

    let server = Arc::new(RwLock::new(server));
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(None),
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    };
    (server, filters)
}

fn build_filters_with_counting_handler(
    invocations: Arc<AtomicUsize>,
) -> (Arc<RwLock<RpcServer>>, RpcFilters) {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(vec![RpcHandler::new(
        RpcMethodDescriptor::new("ping"),
        Arc::new(move |_, _| {
            invocations.fetch_add(1, Ordering::SeqCst);
            Ok(Value::Null)
        }),
    )]);

    let server = Arc::new(RwLock::new(server));
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(None),
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    };
    (server, filters)
}

fn build_filters_with_auth(
    auth: Arc<Option<BasicAuth>>,
    include_wallet: bool,
) -> (Arc<RwLock<RpcServer>>, RpcFilters) {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(RpcServerNode::register_handlers());
    if include_wallet {
        server.register_handlers(crate::rpc_server_wallet::RpcServerWallet::register_handlers());
    }

    let server = Arc::new(RwLock::new(server));
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth,
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    };
    (server, filters)
}

/// Registers a public `ping` and a protected `secret`, each counting how often
/// its handler body actually runs.
fn build_server_with_protected_counter(
    public_calls: Arc<AtomicUsize>,
    protected_calls: Arc<AtomicUsize>,
) -> Arc<RwLock<RpcServer>> {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(vec![
        RpcHandler::new(
            RpcMethodDescriptor::new("ping"),
            Arc::new(move |_, _| {
                public_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Value::String("pong".to_string()))
            }),
        ),
        RpcHandler::new(
            RpcMethodDescriptor::new_protected("secret"),
            Arc::new(move |_, _| {
                protected_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Value::String("classified".to_string()))
            }),
        ),
    ]);
    Arc::new(RwLock::new(server))
}

fn filters_for(server: &Arc<RwLock<RpcServer>>, auth: Option<BasicAuth>) -> RpcFilters {
    RpcFilters {
        server: Arc::downgrade(server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(auth),
        rate_limiter: None,
        cors: None,
        max_batch_size: 1024,
    }
}

fn routes_for(server: &Arc<RwLock<RpcServer>>, auth: Option<BasicAuth>) -> Router {
    build_rpc_routes(
        Arc::downgrade(server),
        Arc::new(HashSet::new()),
        Arc::new(auth),
        RpcServerConfig::default(),
        None,
    )
}

fn test_credentials() -> BasicAuth {
    BasicAuth {
        user: b"testuser".to_vec(),
        pass: b"testpass".to_vec(),
    }
}

fn basic_header(user: &str, pass: &str) -> String {
    format!("Basic {}", Base64::encode(format!("{user}:{pass}")))
}

fn error_code(response: &Value) -> Option<i64> {
    response
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| error.get("code"))
        .and_then(Value::as_i64)
}

const ACCESS_DENIED: i64 = -600;

/// `depth` arrays, one inside the other.
#[cfg(feature = "jsonrpsee-server")]
fn nested_arrays(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

mod part_1;
mod part_2;

#[tokio::test]
async fn rest_v1_routes_delegate_to_rpc_handlers_and_enforce_basic_auth() {
    let (server, _filters) = build_filters_with_handlers();
    let open_router = build_rpc_routes(
        Arc::downgrade(&server),
        Arc::new(HashSet::new()),
        Arc::new(None),
        RpcServerConfig::default(),
        None,
    );

    let (status, _headers, body) = send_test_request(
        &open_router,
        axum::http::Request::builder()
            .uri("/api/v1/height")
            .body(axum::body::Body::empty())
            .expect("req"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(json["jsonrpc"], "2.0");
    assert!(json["result"].is_u64(), "expected block count: {json}");

    let (status, _headers, body) = send_test_request(
        &open_router,
        axum::http::Request::builder()
            .uri("/api/v1/version")
            .body(axum::body::Body::empty())
            .expect("req"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).expect("json");
    assert!(
        json["result"]["useragent"].is_string(),
        "expected version: {json}"
    );

    let (status, _headers, body) = send_test_request(
        &open_router,
        axum::http::Request::builder()
            .uri("/api/v1/blocks/0")
            .body(axum::body::Body::empty())
            .expect("req"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).expect("json");
    assert!(
        json.get("result").is_some() || json.get("error").is_some(),
        "expected valid RPC envelope: {json}"
    );

    for path in [
        "/api/v1/committee",
        "/api/v1/validators",
        "/api/v1/contracts/0xd2a4cff31913016155e38e474a2c06d08be276cf",
    ] {
        let (status, _headers, body) = send_test_request(
            &open_router,
            axum::http::Request::builder()
                .uri(path)
                .body(axum::body::Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "path={path}");
        let json: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(json["jsonrpc"], "2.0", "path={path}");
        assert!(
            json.get("result").is_some() || json.get("error").is_some(),
            "expected valid RPC envelope for {path}: {json}"
        );
    }

    let auth_router = build_rpc_routes(
        Arc::downgrade(&server),
        Arc::new(HashSet::new()),
        Arc::new(Some(test_credentials())),
        RpcServerConfig::default(),
        None,
    );
    let (status, _headers, _body) = send_test_request(
        &auth_router,
        axum::http::Request::builder()
            .uri("/api/v1/height")
            .body(axum::body::Body::empty())
            .expect("req"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn mcp_route_enforces_shared_rate_limiter() {
    let settings = RpcServerConfig {
        max_requests_per_second: 1,
        rate_limit_burst: 1,
        ..RpcServerConfig::default()
    };
    let limiter = build_rate_limiter(&settings);
    let router =
        build_discovery_and_mcp_routes(Weak::new(), Arc::new(None), "0.26.0", 1024 * 1024, limiter);
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    let peer: SocketAddr = "127.0.0.1:41234".parse().expect("addr");

    let mut first = axum::http::Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(CONTENT_LENGTH, body.len().to_string())
        .body(axum::body::Body::from(body.to_vec()))
        .expect("req");
    first.extensions_mut().insert(peer);
    let (status1, _, _) = send_test_request(&router, first).await;
    assert_eq!(status1, StatusCode::OK);

    let mut second = axum::http::Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(CONTENT_LENGTH, body.len().to_string())
        .body(axum::body::Body::from(body.to_vec()))
        .expect("req");
    second.extensions_mut().insert(peer);
    let (status2, _, resp_body) = send_test_request(&router, second).await;
    assert_eq!(status2, StatusCode::TOO_MANY_REQUESTS);
    let json: Value = serde_json::from_slice(&resp_body).expect("json");
    assert_eq!(json["error"]["code"], RpcError::too_many_requests().code());
}
