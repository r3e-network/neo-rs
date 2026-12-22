#![allow(dead_code, unused_imports)]
use super::cors::verify_basic_auth;
use super::handlers::process_body;
use super::*;
use crate::middleware::{RateLimitCheckResult, RateLimitTier};
use crate::rpc_server::RpcHandler;
use crate::rpc_server::RpcMethodDescriptor;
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

#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_route_enforces_shared_rate_limiter() {
    let settings = RpcServerConfig {
        max_requests_per_second: 1,
        rate_limit_burst: 1,
        ..RpcServerConfig::default()
    };
    let limiter = build_rate_limiter(&settings);
    let router = build_discovery_and_mcp_routes(
        Weak::new(),
        Arc::new(HashSet::new()),
        Arc::new(None),
        "1.0.0",
        1024 * 1024,
        limiter,
        crate::openapi::DiscoveryCapabilities {
            mcp: true,
            ..Default::default()
        },
    );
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

#[tokio::test]
async fn mcp_route_enforces_disabled_methods_and_batch_budget_halts_excess() {
    use crate::rpc_server::{RpcHandler, RpcMethodDescriptor};
    use crate::rpc_transport::HeavyCallLimiter;
    use std::time::Duration;

    // 1. /mcp must reject tools whose underlying RPC method is in disabled_methods.
    let mut rpc = RpcServer::new(test_system(), RpcServerConfig::default());
    rpc.register_method(RpcHandler::new(
        RpcMethodDescriptor::new("getcontractstate"),
        Arc::new(|_srv, _params| Ok(json!({ "ok": true }))),
    ));
    rpc.register_method(RpcHandler::new(
        RpcMethodDescriptor::new("invokescript"),
        Arc::new(|_srv, _params| Ok(json!({ "gasconsumed": "100" }))),
    ));
    let server = Arc::new(RwLock::new(rpc));
    #[cfg(feature = "mcp")]
    {
        let mut disabled = HashSet::new();
        disabled.insert("getcontractstate".to_string());
        let router = build_discovery_and_mcp_routes(
            Arc::downgrade(&server),
            Arc::new(disabled),
            Arc::new(None),
            "1.0.0",
            1024 * 1024,
            None,
            crate::openapi::DiscoveryCapabilities {
                mcp: true,
                ..Default::default()
            },
        );
        let body = br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"neo_get_contract_manifest","arguments":{"contract":"0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5"}}}"#;
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(CONTENT_LENGTH, body.len().to_string())
            .body(axum::body::Body::from(body.to_vec()))
            .expect("req");
        let (status, _, resp_body) = send_test_request(&router, req).await;
        assert_eq!(status, StatusCode::OK);
        let resp_text = String::from_utf8_lossy(&resp_body);
        assert!(
            resp_text.contains("Access denied")
                || resp_text.contains("-32602")
                || resp_text.contains("-32000"),
            "expected disabled_methods denial in /mcp response, got: {resp_text}"
        );
    }

    // 2. HeavyCallLimiter waits asynchronously without blocking OS threads and times out when saturated.
    let heavy = Arc::new(HeavyCallLimiter::new(2));
    assert_eq!(heavy.set_effective_cap(1), 1);
    assert_eq!(heavy.stats(), (0, 1, 2, 0));
    let guard = heavy
        .acquire_timeout(Duration::from_millis(50))
        .await
        .expect("slot");
    assert!(heavy.try_acquire().is_none());
    assert!(
        heavy
            .acquire_timeout(Duration::from_millis(20))
            .await
            .is_none()
    );
    assert_eq!(heavy.stats().3, 2);
    drop(guard);
    assert_eq!(heavy.set_effective_cap(99), 2);
    assert!(
        heavy
            .acquire_timeout(Duration::from_millis(50))
            .await
            .is_some()
    );

    // 3. Batch budget stops further entries once heavy-call cap or cumulative GAS is reached.
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(None),
        rate_limiter: None,
        cors: None,
        max_batch_size: 10,
    };
    let batch = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "invokescript", "params": []}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "invokescript", "params": []}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "invokescript", "params": []}),
    ];
    let (body, _) = handlers::process_array_with_budget(
        batch,
        &filters,
        None,
        None,
        Duration::from_secs(5),
        1,
        1_000,
    );
    let arr = body.expect("batch body").into_value();
    assert_eq!(arr.as_array().unwrap().len(), 3);
    assert!(arr[0]["result"].is_object());
    assert_eq!(arr[1]["error"]["code"], -32000);
    assert_eq!(arr[2]["error"]["code"], -32000);
    // Cumulative gas cap (50 < 100 returned by call #1) halts entry #2.
    let gas_batch = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "invokescript", "params": []}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "invokescript", "params": []}),
    ];
    let (gas_body, _) = handlers::process_array_with_budget(
        gas_batch,
        &filters,
        None,
        None,
        Duration::from_secs(5),
        10,
        50,
    );
    let gas_arr = gas_body.expect("gas batch body").into_value();
    assert!(gas_arr[0]["result"].is_object());
    assert_eq!(gas_arr[1]["error"]["code"], -32000);
}

#[test]
fn heavy_rpc_scanner_tolerates_non_string_method_and_counts_entries() {
    let body = br#"[
        {"jsonrpc":"2.0","id":1,"method":123,"params":[]},
        {"jsonrpc":"2.0","id":2,"method":[1,2],"params":[]},
        {"jsonrpc":"2.0","id":3,"method":{"nested":true},"params":[]},
        {"jsonrpc":"2.0","id":4,"method":"invokescript","params":[]},
        {"jsonrpc":"2.0","id":5,"method":"getblockcount","params":[]},
        {"jsonrpc":"2.0","id":6,"method":"invoke\u0066unction","params":[]}
    ]"#;
    assert_eq!(handlers::count_heavy_rpc_invocations(body), 2);
    assert!(handlers::body_may_invoke_heavy_rpc(body));
    assert_eq!(
        handlers::count_heavy_rpc_invocations(br#"{"jsonrpc":"2.0","id":1,"method":null}"#),
        0
    );
}

#[test]
fn heavy_rpc_byte_precheck_skips_light_requests_and_keeps_escapes_and_mixed_case() {
    assert!(!handlers::body_contains_heavy_method_hint(
        br#"{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}"#
    ));
    assert!(!handlers::body_contains_heavy_method_hint(
        br#"{"jsonrpc":"2.0","id":2,"method":"sendrawtransaction","params":["AA=="]}"#
    ));
    assert!(!handlers::body_may_invoke_heavy_rpc(
        br#"[{"jsonrpc":"2.0","id":1,"method":"getbestblockhash","params":[]}]"#
    ));

    // Mixed-case heavy method must hit the hint and be counted.
    let mixed = br#"{"jsonrpc":"2.0","id":3,"method":"InVoKeFuNcTiOn","params":[]}"#;
    assert!(handlers::body_contains_heavy_method_hint(mixed));
    assert_eq!(handlers::count_heavy_rpc_invocations(mixed), 1);

    // Prefix match for debugtrace* and full match for agent simulation.
    let trace = br#"{"jsonrpc":"2.0","id":4,"method":"DebugTraceTransaction","params":[]}"#;
    assert!(handlers::body_contains_heavy_method_hint(trace));
    assert_eq!(handlers::count_heavy_rpc_invocations(trace), 1);

    // Unicode-escaped heavy method must bypass the fast skip via the backslash check.
    let escaped = br#"{"jsonrpc":"2.0","id":5,"method":"\u0069nvokescript","params":[]}"#;
    assert!(handlers::body_contains_heavy_method_hint(escaped));
    assert_eq!(handlers::count_heavy_rpc_invocations(escaped), 1);

    // Non-heavy mention inside params sets the hint safely, then JSON scan returns 0.
    let params_only =
        br#"{"jsonrpc":"2.0","id":6,"method":"getblockcount","params":["findstates"]}"#;
    assert!(handlers::body_contains_heavy_method_hint(params_only));
    assert_eq!(handlers::count_heavy_rpc_invocations(params_only), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_safe_read_rpcs_rest_v1_and_blocking_getpeers_work_in_tokio_runtime() {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(RpcServerNode::register_handlers());
    server.register_handlers(crate::rpc_server_utilities::RpcServerUtilities::register_handlers());
    let server = Arc::new(RwLock::new(server));
    let routes = build_rpc_routes(
        Arc::downgrade(&server),
        Arc::new(HashSet::new()),
        Arc::new(None),
        RpcServerConfig::default(),
        None,
    );

    // 1. Inline-safe POST JSON-RPC calls (getblockcount, getconnectioncount, validateaddress).
    for (method, params) in [
        ("getblockcount", json!([])),
        ("getconnectioncount", json!([])),
        ("validateaddress", json!(["not-an-address"])),
    ] {
        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .unwrap();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/")
            .header("content-length", payload.len().to_string())
            .body(axum::body::Body::from(payload))
            .unwrap();
        let (status, _, body) = send_test_request(&routes, req).await;
        assert_eq!(status, StatusCode::OK, "POST {method}");
        let parsed: Value = serde_json::from_slice(&body).expect("json body");
        assert!(parsed.get("result").is_some(), "POST {method} -> {parsed}");
    }

    // 2. Direct REST v1 GET route (zero JSON-RPC round-trip).
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/height")
        .body(axum::body::Body::empty())
        .unwrap();
    let (status, _, body) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("json body");
    assert!(parsed.get("result").is_some(), "/api/v1/height -> {parsed}");

    // 3. `getpeers` calls `block_on_rpc` and MUST still offload to `spawn_blocking`.
    let peers_payload =
        serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 2, "method": "getpeers", "params": []}))
            .unwrap();
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("content-length", peers_payload.len().to_string())
        .body(axum::body::Body::from(peers_payload))
        .unwrap();
    let (status, _, body) = send_test_request(&routes, req).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).expect("json body");
    assert!(
        parsed["result"]["connected"].is_array(),
        "getpeers -> {parsed}"
    );
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_route_is_not_mounted_when_enable_mcp_is_false() {
    let router = build_discovery_and_mcp_routes(
        Weak::new(),
        Arc::new(HashSet::new()),
        Arc::new(None),
        "1.0.0",
        1024 * 1024,
        None,
        crate::openapi::DiscoveryCapabilities::default(),
    );
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(CONTENT_LENGTH, body.len().to_string())
        .body(axum::body::Body::from(body.to_vec()))
        .expect("req");
    let (status, _, _) = send_test_request(&router, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let llms_req = axum::http::Request::builder()
        .method("GET")
        .uri("/llms.txt")
        .body(axum::body::Body::empty())
        .expect("req");
    let (llms_status, _, _) = send_test_request(&router, llms_req).await;
    assert_eq!(llms_status, StatusCode::NOT_FOUND);

    let openapi_req = axum::http::Request::builder()
        .method("GET")
        .uri("/openapi.json")
        .body(axum::body::Body::empty())
        .expect("req");
    let (openapi_status, _, openapi_body) = send_test_request(&router, openapi_req).await;
    assert_eq!(openapi_status, StatusCode::OK);
    let openapi_text = String::from_utf8_lossy(&openapi_body);
    assert!(!openapi_text.contains("\"/mcp\""));
    assert!(!openapi_text.contains("\"/llms.txt\""));
    assert!(!openapi_text.contains("experimental_"));
    assert!(!openapi_text.contains("deferredtransaction"));
}

#[tokio::test]
async fn discovery_routes_enforce_basic_auth_and_rate_limit() {
    let settings = RpcServerConfig {
        rpc_user: "alice".to_string(),
        rpc_pass: "secret".to_string(),
        max_requests_per_second: 1,
        rate_limit_burst: 1,
        ..RpcServerConfig::default()
    };
    let auth = Arc::new(BasicAuth::from_settings(&settings));
    let limiter = build_rate_limiter(&settings);
    let router = build_discovery_and_mcp_routes(
        Weak::new(),
        Arc::new(HashSet::new()),
        auth,
        "1.0.0",
        1024 * 1024,
        limiter,
        crate::openapi::DiscoveryCapabilities {
            mcp: true,
            ..Default::default()
        },
    );
    let peer: SocketAddr = "127.0.0.1:41235".parse().expect("addr");
    let auth_header = format!(
        "Basic {}",
        neo_cryptography::Base64::encode(b"alice:secret")
    );

    // Unauthenticated requests must be rejected on /openapi.json (and /llms.txt when mcp is compiled).
    let unauth = axum::http::Request::builder()
        .method("GET")
        .uri("/openapi.json")
        .body(axum::body::Body::empty())
        .expect("req");
    let (status, _, _) = send_test_request(&router, unauth).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    #[cfg(feature = "mcp")]
    {
        let unauth_llms = axum::http::Request::builder()
            .method("GET")
            .uri("/llms.txt")
            .body(axum::body::Body::empty())
            .expect("req");
        let (status, _, _) = send_test_request(&router, unauth_llms).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // First authenticated request succeeds; second from same IP hits rate limit.
    let mut first = axum::http::Request::builder()
        .method("GET")
        .uri("/openapi.json")
        .header(AUTHORIZATION, auth_header.as_str())
        .body(axum::body::Body::empty())
        .expect("req");
    first.extensions_mut().insert(peer);
    let (status1, _, _) = send_test_request(&router, first).await;
    assert_eq!(status1, StatusCode::OK);

    let mut second = axum::http::Request::builder()
        .method("GET")
        .uri("/openapi.json")
        .header(AUTHORIZATION, auth_header.as_str())
        .body(axum::body::Body::empty())
        .expect("req");
    second.extensions_mut().insert(peer);
    let (status2, _, _) = send_test_request(&router, second).await;
    assert_eq!(status2, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn health_probes_charge_single_rate_limit_token_and_require_auth() {
    let settings = RpcServerConfig {
        rpc_user: "alice".to_string(),
        rpc_pass: "secret".to_string(),
        max_requests_per_second: 1,
        rate_limit_burst: 1,
        ..RpcServerConfig::default()
    };
    let auth = Arc::new(BasicAuth::from_settings(&settings));
    let limiter = build_rate_limiter(&settings);
    let rpc = Arc::new(RwLock::new(RpcServer::new(test_system(), settings.clone())));
    let routes = build_rpc_routes(
        Arc::downgrade(&rpc),
        Arc::new(HashSet::new()),
        auth,
        settings,
        limiter,
    );
    let auth_header = format!(
        "Basic {}",
        neo_cryptography::Base64::encode(b"alice:secret")
    );
    let peer: SocketAddr = "127.0.0.1:41236".parse().expect("addr");

    for path in ["/livez", "/readyz"] {
        let unauth = axum::http::Request::builder()
            .method("GET")
            .uri(path)
            .body(axum::body::Body::empty())
            .expect("req");
        let (status, _, _) = send_test_request(&routes, unauth).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} must require auth");
    }

    // With burst=1, the first authenticated /livez call must succeed (not 429),
    // and the immediately following /readyz call must hit the shared limit.
    let mut first = axum::http::Request::builder()
        .method("GET")
        .uri("/livez")
        .header(AUTHORIZATION, auth_header.as_str())
        .body(axum::body::Body::empty())
        .expect("req");
    first.extensions_mut().insert(peer);
    let (status1, _, _) = send_test_request(&routes, first).await;
    assert_eq!(status1, StatusCode::OK);

    let mut second = axum::http::Request::builder()
        .method("GET")
        .uri("/readyz")
        .header(AUTHORIZATION, auth_header.as_str())
        .body(axum::body::Body::empty())
        .expect("req");
    second.extensions_mut().insert(peer);
    let (status2, _, _) = send_test_request(&routes, second).await;
    assert_eq!(status2, StatusCode::TOO_MANY_REQUESTS);
}
