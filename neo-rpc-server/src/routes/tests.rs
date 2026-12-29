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

#[test]
fn rest_transfer_filters_keep_asset_alias_and_reject_duplicates() {
    let query: TransferFilterQuery = serde_urlencoded::from_str("assets=one%2Ctwo").unwrap();
    assert_eq!(query.asset.as_deref(), Some("one,two"));
    let range: TransferRangeQuery = serde_urlencoded::from_str("from=1&to=2&assets=one").unwrap();
    assert_eq!(range.asset.as_deref(), Some("one"));
    let both = "asset=one&assets=two";
    assert!(serde_urlencoded::from_str::<TransferFilterQuery>(both).is_err());
    assert!(serde_urlencoded::from_str::<TransferRangeQuery>(both).is_err());
}

#[test]
fn empty_rest_transfer_filters_reach_validation() {
    assert!(filter_object_from_query(None, None, None).is_none());
    let value =
        filter_object_from_query(Some(String::new()), Some("  ".into()), Some(String::new()));
    assert_eq!(
        value,
        Some(serde_json::json!({"asset": "", "address": "  ", "verified_only": ""}))
    );
}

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
    build_rpc_routes(handle, Weak::new(), disabled, auth, settings, rate_limiter)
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
        Arc::downgrade(&server.read().system()),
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

fn test_rpc_post(method: &str, id: Value) -> axum::http::Request<axum::body::Body> {
    let body = json!({"jsonrpc":"2.0","id":id,"method":method,"params":[]}).to_string();
    axum::http::Request::post("/")
        .header(CONTENT_LENGTH, body.len())
        .header("origin", "https://a.example")
        .body(axum::body::Body::from(body))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_cancels_only_queued_reads_and_keeps_running_permits() {
    use std::time::Duration;
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let latch = Arc::new(parking_lot::Mutex::new(Some((entered, wait))));
    let starts = Arc::new(AtomicUsize::new(0));
    let mut rpc = RpcServer::new(test_system(), RpcServerConfig::default());
    let storage_reads = [
        "getstorage",
        "findstorage",
        "getnativecontracts",
        "getnextblockvalidators",
        "getcandidates",
        "getcommittee",
        "getunclaimedgas",
        "getstateroot",
        "getstate",
    ];
    for name in [
        "getproof",
        "experimental_getstoragewithproof",
        "getblock",
        "getblockcount",
        "getblockheadercount",
        "getbestblockhash",
        "getblockhash",
        "getversion",
        "getrawtransaction",
        "getrawmempool",
        "getcontractstate",
        "testmethod",
    ]
    .into_iter()
    .chain(storage_reads)
    {
        let starts = starts.clone();
        let latch = latch.clone();
        rpc.register_method(RpcHandler::new(
            RpcMethodDescriptor::new(name),
            Arc::new(move |_, params| {
                starts.fetch_add(1, Ordering::SeqCst);
                if params.first().and_then(Value::as_str) == Some("running") {
                    let (entered, wait) = latch.lock().take().unwrap();
                    entered.send(()).unwrap();
                    let _ = wait.recv_timeout(Duration::from_secs(5));
                }
                Ok(json!(true))
            }),
        ));
    }
    let limiter = rpc.heavy_rpc_limiter();
    limiter.set_effective_cap(1);
    let server = Arc::new(RwLock::new(rpc));
    let router = routes_for(&server, None);
    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        rt.block_on(async move {
            let post = |body: String| {
                axum::http::Request::post("/")
                    .header(CONTENT_LENGTH, body.len())
                    .body(axum::body::Body::from(body))
                    .unwrap()
            };
            let get = |url: &str| {
                axum::http::Request::get(url)
                    .body(axum::body::Body::empty())
                    .unwrap()
            };
            let call = |method| json!({"jsonrpc":"2.0","id":42,"method":method,"params":[]});
            let notice = json!({"jsonrpc":"2.0","method":"getproof","params":[]});
            let proof = call("getproof");
            let block = call("getblock");
            let mut failures = Vec::new();
            // Last columns are the permit while queued and expected starts after disconnect.
            for (name, req, held, expected) in [
                (
                    "GET",
                    get("/?jsonrpc=2.0&id=42&method=getrawtransaction&params=%5B%5D"),
                    0,
                    0,
                ),
                (
                    "GET proof",
                    get("/?jsonrpc=2.0&id=42&method=getproof&params=%5B%5D"),
                    1,
                    0,
                ),
                ("REST", get("/api/v1/blocks/1"), 0, 0),
                ("count", test_rpc_post("getblockcount", json!(42)), 0, 0),
                (
                    "headers",
                    test_rpc_post("getblockheadercount", json!(42)),
                    0,
                    0,
                ),
                ("best", test_rpc_post("getbestblockhash", json!(42)), 0, 0),
                ("hash", test_rpc_post("getblockhash", json!(42)), 0, 0),
                ("version", test_rpc_post("getversion", json!(42)), 0, 0),
                ("POST", test_rpc_post("getrawtransaction", json!(42)), 0, 0),
                ("pool", test_rpc_post("getrawmempool", json!(42)), 0, 0),
                (
                    "manifest",
                    test_rpc_post("getcontractstate", json!(42)),
                    0,
                    0,
                ),
                ("proof", post(proof.to_string()), 1, 0),
                (
                    "padded",
                    post(format!(
                        "{}{}",
                        " ".repeat(40960),
                        call("getrawtransaction")
                    )),
                    0,
                    0,
                ),
                (
                    "read batch",
                    post(json!([block, call("getrawtransaction")]).to_string()),
                    0,
                    0,
                ),
                ("proof batch", post(json!([proof, block]).to_string()), 1, 0),
                (
                    "storage with proof",
                    test_rpc_post("experimental_getstoragewithproof", json!(42)),
                    1,
                    0,
                ),
                (
                    "storage reads",
                    post(Value::Array(storage_reads.into_iter().map(call).collect()).to_string()),
                    0,
                    0,
                ),
                ("plugin", test_rpc_post("testmethod", json!(42)), 0, 1),
                (
                    "mixed",
                    post(json!([proof, call("testmethod")]).to_string()),
                    1,
                    2,
                ),
                // Neo v3.11.6 ignores notifications (missing `id`): no heavy permit, no execution.
                ("notice", post(notice.to_string()), 0, 0),
                (
                    "with notice",
                    post(json!([block, notice]).to_string()),
                    0,
                    1,
                ),
            ] {
                let (unblock, blocked) = std::sync::mpsc::channel::<()>();
                let (ready, occupied) = tokio::sync::oneshot::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    ready.send(()).unwrap();
                    let _ = blocked.recv_timeout(Duration::from_secs(5));
                });
                occupied.await.unwrap();
                let mut queued = Box::pin(send_test_request(&router, req));
                assert!(
                    tokio::time::timeout(Duration::from_millis(15), &mut queued)
                        .await
                        .is_err(),
                    "{name}"
                );
                assert_eq!(limiter.stats().0, held, "{name}");
                drop(queued);
                let after = limiter.stats().0;
                drop(unblock);
                blocker.await.unwrap();
                tokio::task::spawn_blocking(|| {}).await.unwrap();
                let count = starts.swap(0, Ordering::SeqCst);
                eprintln!("{name}: held={held}, after={after}, starts={count}");
                if count != expected || after != if expected == 0 { 0 } else { held } {
                    failures.push(name);
                }
                assert_eq!(limiter.stats().0, 0);
            }
            let request = post(
                json!({"jsonrpc":"2.0","id":42,"method":"getproof","params":["running"]})
                    .to_string(),
            );
            let mut running = Box::pin(send_test_request(&router, request));
            tokio::select! {
                ready = started => ready.unwrap(),
                _ = &mut running => panic!("running request unexpectedly finished"),
            }
            drop(running);
            assert!(limiter.try_acquire().is_none());
            drop(release);
            tokio::task::spawn_blocking(|| {}).await.unwrap();
            assert_eq!(limiter.stats().0, 0);
            let (_, _, body) = send_test_request(&router, post(proof.to_string())).await;
            let reply: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(reply["id"], 42);
            assert_eq!(reply["result"], true);
            assert_eq!(starts.load(Ordering::SeqCst), 2);
            assert!(failures.is_empty(), "{failures:?}");
        });
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn snapshot_reads_do_not_stall_an_async_rpc_worker() {
    use std::time::{Duration, Instant};
    let (server, _) = build_filters_with_handlers();
    let router = routes_for(&server, None);
    // Simulate the storage backend's bounded 50 ms wait for reader slots.
    server
        .read()
        .system()
        .store()
        .on_new_snapshot(Box::new(|_, _| {
            std::thread::sleep(Duration::from_millis(50));
        }));
    assert!(
        !server
            .read()
            .handlers_guard()
            .get("getblockhash")
            .expect("getblockhash registered")
            .is_inline_safe(),
        "getblockhash must stay off the async worker when storage snapshots block"
    );
    let mut stalled = Vec::new();
    for (method, params) in [("getblock", json!([0, true])), ("getversion", json!([]))] {
        let body = json!({"jsonrpc":"2.0","id":3,"method":method,"params":params}).to_string();
        let request = axum::http::Request::post("/")
            .header(CONTENT_LENGTH, body.len())
            .body(axum::body::Body::from(body))
            .unwrap();
        let mut pending = Box::pin(send_test_request(&router, request));
        let start = Instant::now();
        let first = tokio::time::timeout(Duration::from_millis(10), &mut pending).await;
        let elapsed = start.elapsed();
        eprintln!("{method} async timer {elapsed:?}");
        let (_, _, body) = match first {
            Ok(done) => {
                stalled.push(method);
                done
            }
            Err(_) => pending.await,
        };
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["id"], 3);
        assert!(reply.get("result").is_some(), "{reply}");
    }
    assert!(stalled.is_empty(), "ran inline {stalled:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_mempool_does_not_block_the_async_rpc_worker() {
    let (server, _) = build_filters_with_handlers();
    let router = routes_for(&server, None);
    let pool = server.read().system().context().memory_pool_handle();
    // Isolate a single HTTP worker from the fixture's background actors.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let (ready, acquired) = tokio::sync::oneshot::channel();
                let (release, wait) = std::sync::mpsc::channel::<()>();
                let holder = tokio::task::spawn_blocking(move || {
                    let _guard = pool.lock();
                    ready.send(()).unwrap();
                    let _ = wait.recv_timeout(std::time::Duration::from_secs(2));
                });
                acquired.await.unwrap();
                assert!(server.read().system().mempool().try_lock().is_none());
                let started = std::time::Instant::now();
                let mut call = Box::pin(send_test_request(
                    &router,
                    test_rpc_post("getrawmempool", json!(81)),
                ));
                let waiting =
                    tokio::time::timeout(std::time::Duration::from_millis(25), &mut call).await;
                let elapsed = started.elapsed();
                eprintln!("mempool worker timer {elapsed:?}");
                drop(release);
                holder.await.unwrap();
                assert!(waiting.is_err(), "timer starved for {elapsed:?}");
                let (_, _, body) = call.await;
                let response: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(response["id"], 81);
                assert_eq!(response["result"], json!([]));
            });
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn busy_rpc_writer_preserves_ids_cors_auth_and_rate_limit() {
    let (server, _) = build_filters_with_handlers();
    let settings = RpcServerConfig {
        enable_cors: true,
        allow_origins: vec!["https://a.example".into()],
        ..Default::default()
    };
    let router = build_rpc_routes(
        Arc::downgrade(&server),
        Arc::downgrade(&server.read().system()),
        Arc::new(HashSet::new()),
        Arc::new(None),
        settings,
        None,
    );
    let gated = routes_for(&server, Some(test_credentials()));
    let quota = Arc::new(GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 1,
        burst: 1,
    }));
    let limited = build_rpc_routes(
        Arc::downgrade(&server),
        Arc::downgrade(&server.read().system()),
        Arc::new(HashSet::new()),
        Arc::new(None),
        RpcServerConfig::default(),
        Some(quota),
    );
    let locked = server.clone();
    let (ready, acquired) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || {
        let _writer = locked.write();
        ready.send(()).unwrap();
        let _ = wait.recv_timeout(std::time::Duration::from_secs(2));
    });
    acquired.await.unwrap();
    for (req, id) in [
        (test_rpc_post("getblockcount", json!(73)), json!(73)),
        (
            test_rpc_post("invokescript", json!("heavy")),
            json!("heavy"),
        ),
        (
            axum::http::Request::get("/?jsonrpc=2.0&id=version&method=getversion&params=%5B%5D")
                .header("origin", "https://a.example")
                .body(axum::body::Body::empty())
                .unwrap(),
            json!("version"),
        ),
        (
            axum::http::Request::get("/api/v1/height")
                .header("origin", "https://a.example")
                .body(axum::body::Body::empty())
                .unwrap(),
            json!(1),
        ),
    ] {
        let (status, headers, body) = send_test_request(&router, req).await;
        assert_eq!(status, 200);
        assert_eq!(headers[ACCESS_CONTROL_ALLOW_ORIGIN], "https://a.example");
        let response: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(response["id"], id);
        assert_eq!(response["error"]["code"], -32000, "{response}");
    }
    let (status, headers, _) =
        send_test_request(&gated, test_rpc_post("getblockcount", json!(1))).await;
    assert_eq!(status, 401);
    assert!(headers.contains_key(WWW_AUTHENTICATE));
    let (status, headers, _) =
        send_test_request(&gated, test_rpc_post("invokescript", json!(1))).await;
    assert_eq!(status, 401);
    assert!(headers.contains_key(WWW_AUTHENTICATE));
    let mut nested = json!(null);
    for _ in 0..MAX_PARAMS_DEPTH {
        nested = json!([nested]);
    }
    for (payload, id, code) in [
        (
            json!({"jsonrpc":"2.0","method":"invokescript","params":["a".repeat(8192)],"id":"large"}),
            json!("large"),
            -32000,
        ),
        (
            json!({"jsonrpc":"2.0","method":"invokescript","params":nested,"id":56}),
            Value::Null,
            RpcError::bad_request().code(),
        ),
        (
            json!([{"jsonrpc":"2.0","method":"invokescript","id":24},{"jsonrpc":"2.0","method":"getblockcount","id":25}]),
            Value::Null,
            -32000,
        ),
    ] {
        let body = payload.to_string();
        let req = axum::http::Request::post("/")
            .header(CONTENT_LENGTH, body.len())
            .body(axum::body::Body::from(body))
            .unwrap();
        let (_, _, response) = send_test_request(&router, req).await;
        let response: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(response["id"], id, "{response}");
        assert_eq!(response["error"]["code"], code, "{response}");
    }
    for code in [-32000, RpcError::too_many_requests().code()] {
        let (_, _, body) =
            send_test_request(&limited, test_rpc_post("getblockhash", json!(8))).await;
        let response: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(response["error"]["code"], code, "{response}");
    }
    drop(release);
    holder.await.unwrap();
    let (_, _, body) = send_test_request(&router, test_rpc_post("getblockcount", json!(73))).await;
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["result"], 1);
}

#[tokio::test]
async fn saturated_heavy_rpc_preserves_request_id_and_cancelling_waiter_leaks_no_slot() {
    let (server, _) = build_filters_with_handlers();
    let router = routes_for(&server, None);
    let limiter = server.read().heavy_rpc_limiter();
    limiter.set_effective_cap(1);
    let permit = limiter.try_acquire().unwrap();
    let occupied = limiter.stats();
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_millis(25),
        send_test_request(&router, test_rpc_post("invokescript", json!(19))),
    )
    .await;
    assert!(cancelled.is_err());
    assert_eq!(limiter.stats(), occupied);
    let (_, _, body) = send_test_request(&router, test_rpc_post("invokescript", json!(20))).await;
    let response: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response["error"]["code"], -32000);
    assert_eq!(response["id"], 20, "{response}");
    assert_eq!(limiter.stats().3, occupied.3 + 1);
    drop(permit);
    assert_eq!(limiter.stats().0, 0);
    assert!(limiter.try_acquire().is_some());
}

#[tokio::test]
async fn heavy_notifications_and_oversized_batches_need_no_execution_permit() {
    let (server, _) = build_filters_with_handlers();
    let router = routes_for(&server, None);
    let limiter = server.read().heavy_rpc_limiter();
    limiter.set_effective_cap(1);
    let _permit = limiter.try_acquire().unwrap();
    // Hold the sole slot through both requests. An attempted acquisition
    // must either return busy or increment rejected_total. Measuring route
    // latency instead also counts unrelated blocking-pool scheduling.
    let occupied = limiter.stats();
    assert_eq!(occupied.0, 1);
    assert_eq!(occupied.1, 1);
    let watchdog = std::time::Duration::from_secs(10);
    let batch = br#"[{"method":"invokescript"},{"method":"getblockcount","id":3}]"#;
    let request = axum::http::Request::post("/")
        .header(CONTENT_LENGTH, batch.len())
        .body(axum::body::Body::from(&batch[..]))
        .unwrap();
    let (status, _, body) = tokio::time::timeout(watchdog, send_test_request(&router, request))
        .await
        .expect("notification batch did not complete");
    assert_eq!(limiter.stats(), occupied, "notification consumed a permit");
    assert_eq!(status, StatusCode::OK);
    let reply: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply.as_array().unwrap().len(), 1);
    assert_eq!(reply[0]["id"], 3);
    assert_eq!(reply[0]["result"], 1);
    let entries = vec![json!({"method":"invokescript","id":1}); 11];
    let body = serde_json::to_vec(&entries).unwrap();
    let request = axum::http::Request::post("/")
        .header(CONTENT_LENGTH, body.len())
        .body(axum::body::Body::from(body))
        .unwrap();
    let (status, _, body) = tokio::time::timeout(watchdog, send_test_request(&router, request))
        .await
        .expect("oversized batch did not complete");
    assert_eq!(status, StatusCode::OK);
    let reply: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["error"]["code"], -32600);
    assert_eq!(
        limiter.stats(),
        occupied,
        "oversized batch consumed a permit"
    );
}

#[tokio::test]
async fn rest_v1_routes_delegate_to_rpc_handlers_and_enforce_basic_auth() {
    let (server, _filters) = build_filters_with_handlers();
    let open_router = build_rpc_routes(
        Arc::downgrade(&server),
        Arc::downgrade(&server.read().system()),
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
        Arc::downgrade(&server.read().system()),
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
    rpc.register_method(RpcHandler::new(
        RpcMethodDescriptor::new("getproof"),
        Arc::new(|_srv, _params| Ok(json!({ "proof": "example" }))),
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

    // 3. Proof calls retain their separate count cap. All calls share the
    // time budget and all reported VM costs count towards cumulative GAS.
    let filters = RpcFilters {
        server: Arc::downgrade(&server),
        disabled: Arc::new(HashSet::new()),
        auth: Arc::new(None),
        rate_limiter: None,
        cors: None,
        max_batch_size: 10,
    };
    let batch = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "getproof", "params": []}),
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
    let (timed, _) = handlers::process_array_with_budget(
        vec![json!({"id":null,"method":"invokescript"})],
        &filters,
        None,
        None,
        Duration::ZERO,
        10,
        1_000,
    );
    assert_eq!(timed.unwrap().into_value()[0]["error"]["code"], -32000);
}

#[tokio::test]
async fn standard_invocations_use_the_configured_batch_limit() {
    let count = Arc::new(AtomicUsize::new(0));
    let mut rpc = RpcServer::new(test_system(), RpcServerConfig::default());
    let names = ["invokescript", "invokefunction", "invokecontractverify"];
    for name in names {
        let calls = count.clone();
        rpc.register_method(RpcHandler::new(
            RpcMethodDescriptor::new(name),
            Arc::new(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"gasconsumed":"30"}))
            }),
        ));
    }
    let rpc = Arc::new(RwLock::new(rpc));
    let mut filters = filters_for(&rpc, None);
    for limit in [0, RpcServerConfig::default().max_batch_size, 11, 32] {
        filters.max_batch_size = limit;
        for size in [1, 8, 9, 10, 11, 32] {
            count.store(0, Ordering::SeqCst);
            let entries: Vec<_> = (0..size)
                .map(|id| json!({"method":names[id % names.len()].to_ascii_uppercase(),"id":id}))
                .collect();
            let body = serde_json::to_vec(&entries).unwrap();
            let (reply, denied) = process_body(&filters, None, &body, None);
            assert!(!denied);
            let reply = reply.unwrap();
            if size > limit {
                assert_eq!(count.load(Ordering::SeqCst), 0);
                assert_eq!(reply["error"]["code"], -32600);
                assert_eq!(
                    reply["error"]["data"],
                    format!("Batch size exceeds the maximum of {limit}.")
                );
            } else {
                assert_eq!(count.load(Ordering::SeqCst), size);
                assert_eq!(reply.as_array().unwrap().len(), size);
                assert_eq!(reply[size - 1]["result"]["gasconsumed"], "30");
            }
        }
    }
}

#[tokio::test]
async fn raw_batches_reserve_exact_bytes_and_preserve_mixed_responses() {
    let (_server, filters) = build_filters_with_handlers();
    let check = |entries: Vec<Value>, all_raw: bool| {
        let expected: Vec<_> = entries
            .iter()
            .filter_map(|request| {
                let body = serde_json::to_vec(request).unwrap();
                process_body(&filters, None, &body, None).0
            })
            .collect();
        let (body, unauthorized) = handlers::process_array_with_budget(
            entries,
            &filters,
            None,
            None,
            std::time::Duration::from_secs(5),
            64,
            i64::MAX,
        );
        assert!(!unauthorized);
        let Some(RpcResponseBody::Raw(bytes)) = body else {
            panic!("expected pre-serialized responses");
        };
        if all_raw {
            assert_eq!(bytes.len(), bytes.capacity());
        }
        assert_eq!(bytes, serde_json::to_vec(&expected).unwrap());
    };

    for count in [1, 8, 32] {
        let mut entries: Vec<_> = (0..count)
            .map(|i| json!({"jsonrpc":"2.0","id":i,"method":"getblockheader","params":[0,1]}))
            .collect();
        entries.insert(0, json!({"jsonrpc":"2.0","method":"getblockcount"}));
        check(entries, true);
    }
    let escaped = "λ\\\"\n".repeat(128);
    check(
        vec![
            json!({"jsonrpc":"2.0","id":escaped,"method":"getblockcount"}),
            json!({"jsonrpc":"2.0","id":escaped,"method":"unknown"}),
            json!({"jsonrpc":"2.0","method":"getblockcount"}),
            json!({"jsonrpc":"2.0","id":null,"method":"getblockcount"}),
        ],
        false,
    );
}

#[test]
fn method_keys_borrow_unchanged_bytes_and_keep_tiers() {
    use crate::rpc_helpers::rpc_method_key;
    use std::borrow::Cow;

    for name in ["", "getblockcount", "Écho价", "i\u{307}", "plugin_123"] {
        assert!(matches!(rpc_method_key(name), Cow::Borrowed(key) if key == name));
    }
    for (name, tier) in [
        ("GETBlockCount", RateLimitTier::Cheap),
        ("GetBlockHeader", RateLimitTier::Standard),
        ("gEtPrOoF", RateLimitTier::Expensive),
        ("SendRawTransaction", RateLimitTier::Write),
        ("İnvokeScript", RateLimitTier::Standard),
    ] {
        assert_eq!(rpc_method_key(name), name.to_ascii_lowercase());
        assert_eq!(RateLimitTier::from_method(name), tier);
        assert_eq!(RateLimitTier::from_method(&name.to_ascii_lowercase()), tier);
    }
    let mut long = "x".repeat(65_536);
    assert!(matches!(rpc_method_key(&long), Cow::Borrowed(_)));
    long.push('Z');
    assert_eq!(rpc_method_key(&long), long.to_ascii_lowercase());
}

#[tokio::test]
async fn method_key_lookup_preserves_disabled_shed_and_unknown_names() {
    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let mut server = RpcServer::new(
        crate::test_support::test_system_with(settings),
        RpcServerConfig {
            disabled_methods: vec!["BloCked".into()],
            ..Default::default()
        },
    );
    for name in [
        "Écho价",
        "blocked",
        "findstates",
        "debugtraceprobe",
        "traverseiterator",
    ] {
        server.register_method(RpcHandler::new(
            RpcMethodDescriptor::new(name),
            Arc::new(|_, _| Ok(json!(true))),
        ));
    }
    assert_eq!(
        server.dispatch_registered_call("ÉCHo价", &[]).unwrap(),
        true
    );
    assert_eq!(
        server
            .dispatch_registered_call("BLOCKED", &[])
            .unwrap_err()
            .code(),
        RpcError::access_denied().code()
    );
    server.set_emergency_shed_expensive(true);
    let server = Arc::new(RwLock::new(server));
    let mut filters = filters_for(&server, None);
    filters.disabled = Arc::new(HashSet::from(["blocked".into()]));
    let methods = [
        "ÉchO价",
        "éChO价",
        "BlOCkeD",
        "FindStates",
        "DebugTRACEprobe",
        "TraverseIterator",
    ];
    let batch: Vec<_> = methods
        .iter()
        .map(|name| json!({"id":name,"method":name}))
        .collect();
    let (reply, denied) = process_body(&filters, None, &serde_json::to_vec(&batch).unwrap(), None);
    assert!(!denied);
    let reply = reply.unwrap();
    let reply = reply.as_array().unwrap();
    assert_eq!(reply.len(), methods.len());
    for (i, method) in methods.iter().enumerate() {
        assert_eq!(reply[i]["id"], *method);
    }
    assert_eq!(reply[0]["result"], true);
    assert_eq!(reply[1]["error"]["code"], -32601);
    assert_eq!(reply[1]["error"]["data"], "éChO价");
    assert_eq!(reply[2]["error"]["code"], ACCESS_DENIED);
    for entry in &reply[3..] {
        assert_eq!(entry["error"]["code"], -32000);
    }
}

#[test]
fn heavy_rpc_scan_matches_only_exact_decoded_keys() {
    use handlers::scan_post_methods;

    let cases: &[(&[u8], (usize, bool))] = &[
        (br#"{"m\u0065thod":"GetProof","\u0069d":null}"#, (1, true)),
        (br#"{"Method":"getproof","id":1}"#, (0, false)),
        (br#"{"method":"getproof","ID":1}"#, (0, false)),
        (br#"{"method":"getproof"}"#, (0, false)),
        (
            br#"[{"method":"getproof"},{"method":"invokescript","\u0069d":null}]"#,
            (1, false),
        ),
        (br#"{"method":"getproof","id":1,"id":2}"#, (1, true)),
        (
            br#"{"method":"getproof","m\u0065thod":"GETPROOF","id":1}"#,
            (2, false),
        ),
        (br#"{"method":"getproof","id":1,"\ud800":0}"#, (0, false)),
        (b"{\"method\":\"getproof\",\"id\":1,\"\xff\":0}", (0, false)),
    ];
    for &(raw, expected) in cases {
        assert_eq!(scan_post_methods(raw, usize::MAX), expected, "{raw:?}");
    }
}

#[test]
fn heavy_rpc_scan_limits_cancellation_to_unambiguous_reads() {
    use handlers::scan_post_methods;
    let proof = json!({"method":"getproof","id":1});
    for other in [
        json!({"method":"sendrawtransaction","id":2}),
        json!({"method":"getplugin","id":2}),
        json!({"method":"getblock"}),
        json!({"method":null,"id":2}),
        Value::Null,
    ] {
        assert_eq!(
            scan_post_methods(json!([proof, other]).to_string().as_bytes(), 2),
            (1, false)
        );
    }
    assert_eq!(
        scan_post_methods(br#"{"method":"getplugin","method":"getproof","id":1}"#, 0),
        (1, false)
    );
    assert_eq!(
        scan_post_methods(
            br#"[{"method":"GETPROOF","id":1},{"method":"getbl\u006fck","id":2}]"#,
            2
        ),
        (1, true)
    );
}

#[test]
fn heavy_rpc_scan_checks_only_the_outer_batch_size() {
    use handlers::scan_post_methods;
    let body = br#"[{"method":"getproof","params":[[1,2,3],[4,5,6]],"id":null},{"method":"getblock","id":1}]"#;
    assert_eq!(scan_post_methods(body, 2), (1, true));
    assert_eq!(scan_post_methods(body, 1), (0, false));
    assert_eq!(scan_post_methods(body, 0), (0, false));
    let nested = br#"[[{"method":"getproof","id":1}],{"method":"invokescript","id":2}]"#;
    assert_eq!(scan_post_methods(nested, 2), (1, false));
    let truncated = &body[..body.len() - 1];
    assert_eq!(scan_post_methods(truncated, 2), (0, false));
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
        Arc::downgrade(&server.read().system()),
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
        rpc_pass: "secret".to_string().into(),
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
async fn rpc_health_fails_when_the_server_is_gone_even_if_the_system_survives() {
    let (server, _) = build_filters_with_handlers();
    let system = server.read().system();
    let router = routes_for(&server, None);
    drop(server);
    for (path, field) in [("/livez", "live"), ("/readyz", "ready")] {
        let req = axum::http::Request::get(path)
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, bytes) = send_test_request(&router, req).await;
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, 503, "{path} {response}");
        assert_eq!(response[field], false);
        assert_eq!(response["reason"], "rpc_server_unavailable");
    }
    assert!(!system.is_persistence_poisoned());
}

#[tokio::test]
async fn rpc_health_does_not_wait_for_a_server_writer() {
    let (server, _) = build_filters_with_handlers();
    let system = Arc::downgrade(&server.read().system());
    let (ready, acquired) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let locked = Arc::clone(&server);
    let holder = tokio::task::spawn_blocking(move || {
        let _writer = locked.write();
        ready.send(()).unwrap();
        wait.recv_timeout(std::time::Duration::from_secs(2)).is_ok()
    });
    acquired.await.unwrap();
    let started = std::time::Instant::now();
    let router = build_rpc_routes(
        Arc::downgrade(&server),
        system,
        Arc::new(HashSet::new()),
        Arc::new(None),
        RpcServerConfig::default(),
        None,
    );
    for (path, field) in [("/livez", "live"), ("/readyz", "ready")] {
        let req = axum::http::Request::get(path)
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, bytes) = send_test_request(&router, req).await;
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, 200);
        assert_eq!(response[field], true);
    }
    let elapsed = started.elapsed();
    let _ = release.send(());
    eprintln!("constructing RPC routes plus both probes under writer: {elapsed:?}");
    assert!(
        holder.await.unwrap(),
        "RPC probes waited for the writer for {elapsed:?}"
    );
}

#[tokio::test]
async fn rpc_health_preserves_poisoned_response_without_touching_persistence() {
    for field in ["live", "ready"] {
        let response = rpc_probe_response(field, Some(Err("persistence_poisoned")));
        assert_eq!(response.status(), 503);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value[field], false);
        assert_eq!(value["reason"], "persistence_poisoned");
    }

    let response = rpc_probe_response("ready", Some(Err("indexer_unhealthy")));
    assert_eq!(response.status(), 503);
    let bytes = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["ready"], false);
    assert_eq!(value["reason"], "indexer_unhealthy");
}

#[tokio::test]
async fn health_probes_charge_single_rate_limit_token_and_require_auth() {
    let settings = RpcServerConfig {
        rpc_user: "alice".to_string(),
        rpc_pass: "secret".to_string().into(),
        max_requests_per_second: 1,
        rate_limit_burst: 1,
        ..RpcServerConfig::default()
    };
    let auth = Arc::new(BasicAuth::from_settings(&settings));
    let limiter = build_rate_limiter(&settings);
    let rpc = Arc::new(RwLock::new(RpcServer::new(test_system(), settings.clone())));
    let routes = build_rpc_routes(
        Arc::downgrade(&rpc),
        Arc::downgrade(&rpc.read().system()),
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

#[tokio::test]
async fn test_ws_origin_check() {
    let router = build_ws_route(
        Arc::new(crate::ws::WsEventBridge::new(16)),
        Arc::new(crate::ws::SubscriptionManager::new()),
        Arc::new(None),
        crate::rpc_transport::WsConnectionLimiter::new(4, 4),
        false,
    );
    let ws_req = |host: &str, origin: axum::http::HeaderValue| {
        axum::http::Request::builder()
            .method("GET")
            .uri("/ws")
            .header(axum::http::header::HOST, host)
            .header(axum::http::header::ORIGIN, origin)
            .header(axum::http::header::CONNECTION, "Upgrade")
            .header(axum::http::header::UPGRADE, "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(axum::body::Body::empty())
            .expect("req")
    };

    // Non-UTF-8 Origin must be rejected (403), never skipped.
    let bad_utf8 = axum::http::HeaderValue::from_bytes(b"\xff\xfe").unwrap();
    let (status, _, _) = send_test_request(&router, ws_req("127.0.0.1:10332", bad_utf8)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Native TLS listeners must reject http:// Origin scheme downgrade.
    let tls_router = build_ws_route(
        Arc::new(crate::ws::WsEventBridge::new(16)),
        Arc::new(crate::ws::SubscriptionManager::new()),
        Arc::new(None),
        crate::rpc_transport::WsConnectionLimiter::new(4, 4),
        true,
    );
    let http_origin = axum::http::HeaderValue::from_static("http://rpc.example.com");
    let (tls_status, _, _) =
        send_test_request(&tls_router, ws_req("rpc.example.com", http_origin)).await;
    assert_eq!(tls_status, StatusCode::FORBIDDEN);
    let https_origin = axum::http::HeaderValue::from_static("https://rpc.example.com");
    let (tls_ok, _, _) =
        send_test_request(&tls_router, ws_req("rpc.example.com", https_origin)).await;
    assert_ne!(tls_ok, StatusCode::FORBIDDEN);

    // Cross-port Origin on same hostname must be rejected (403).
    let cross_port = axum::http::HeaderValue::from_static("http://127.0.0.1");
    let (status, _, _) = send_test_request(&router, ws_req("127.0.0.1:10332", cross_port)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Exact bracketed IPv6 host:port match must pass the Origin check (not 403).
    let ok_v6 = axum::http::HeaderValue::from_static("http://[::1]:10332");
    let (status, _, _) = send_test_request(&router, ws_req("[::1]:10332", ok_v6)).await;
    assert_ne!(status, StatusCode::FORBIDDEN);
}
