//! Health endpoint for neo-node.
//!
//! Provides a simple, unauthenticated HTTP health check and Prometheus
//! metrics endpoint for monitoring. Because nothing gates these routes, the
//! listener binds loopback by default and only reports values a scraper needs.
//! It speaks HTTP/1 only, cuts off a request head that does not arrive in time,
//! and serves no more than a fixed number of connections at once.

pub(crate) const DEFAULT_MAX_HEADER_LAG: u32 = 300;
pub(crate) const HEIGHT_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
// A healthy sampler publishes every second. Allow five intervals for transient delays.
const HEIGHT_SAMPLE_MAX_AGE: Duration = HEIGHT_SAMPLE_INTERVAL.saturating_mul(5);
/// Default listener address: loopback only.
pub(crate) const DEFAULT_BIND: std::net::IpAddr =
    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
/// Port of the `[telemetry.metrics]` listener when the profile sets none.
pub(crate) const DEFAULT_METRICS_PORT: u16 = 9090;

/// The `(address, port)` pairs the health and metrics server listens on.
///
/// `cli` is the `--health-port` / `--health-bind` pair and `metrics` the enabled
/// `[telemetry.metrics]` section, both already resolved to an address and a port.
/// Both listeners open when they name different sockets, so a container can keep
/// its health check on a private port while a scraper reaches the profile's.
pub(crate) fn listener_addresses(
    cli: Option<(String, u16)>,
    metrics: Option<(String, u16)>,
) -> Vec<(String, u16)> {
    let mut listeners: Vec<(String, u16)> = cli.into_iter().collect();
    if let Some(metrics) = metrics {
        let same_socket = |address: &str, port: u16| {
            address.parse::<std::net::IpAddr>().ok() == metrics.0.parse::<std::net::IpAddr>().ok()
                && port == metrics.1
        };
        if !listeners
            .iter()
            .any(|(address, port)| same_socket(address, *port))
        {
            listeners.push(metrics);
        }
    }
    listeners
}

/// The header lag `/healthz` tolerates. `0` switches the check off, as the
/// `--health-max-header-lag` help documents.
pub(crate) fn max_header_lag(configured: Option<u32>) -> u32 {
    match configured {
        Some(0) => u32::MAX,
        Some(lag) => lag,
        None => DEFAULT_MAX_HEADER_LAG,
    }
}

/// Resolves the configured listener address and port.
///
/// # Errors
///
/// Returns a message naming the rejected address when it does not parse as an
/// IP address.
pub(crate) fn resolve_bind(address: &str, port: u16) -> Result<std::net::SocketAddr, String> {
    address
        .parse::<std::net::IpAddr>()
        .map(|ip| std::net::SocketAddr::new(ip, port))
        .map_err(|_| format!("invalid bind address '{address}'"))
}

#[derive(Debug, Clone, Default)]
pub(crate) struct HealthState {
    pub height_sampled_at: Option<Instant>,
    pub current_height: u32,
    pub header_height: u32,
    pub block_height: u32,
    pub peer_count: u32,
    pub mempool_size: u32,
    pub is_syncing: bool,
    pub is_shutting_down: bool,
    pub fatal_error: bool,
}

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Json};
use axum::routing::get;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::sync::{RwLock, Semaphore, watch};
use tokio::task::JoinSet;

/// Resource limits of the health listener.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// Longest a connection may take to send a request head. A slower one is
    /// closed before any route sees it, so an idle connection cannot hold its
    /// task and socket for longer than this.
    header_timeout: Duration,
    /// Most connections served at once. A connection that arrives while they are
    /// all taken is closed at once instead of parking on a task that holds a
    /// socket.
    max_connections: usize,
    /// How long open connections get to finish the request they are serving once
    /// shutdown is signalled.
    shutdown_grace: Duration,
}

impl Limits {
    /// What [`serve_health_with_state`] runs with.
    const DEFAULT: Self = Self {
        header_timeout: Duration::from_secs(15),
        max_connections: 64,
        shutdown_grace: Duration::from_secs(10),
    };
}

/// Pause after a failed accept, so an error that persists (file descriptors
/// exhausted) is not spun on.
const ACCEPT_RETRY: Duration = Duration::from_millis(250);

/// Serves the health endpoint with shared runtime state until shutdown resolves.
pub(crate) async fn serve_health_with_state<F>(
    bind: std::net::SocketAddr,
    max_header_lag: u32,
    rpc_enabled: bool,
    health_state: Arc<RwLock<HealthState>>,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    // Bound before the server starts, so an address in use is an error rather
    // than a panic on a detached task.
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let address = listener.local_addr()?;
    tracing::info!(target: "neo", %address, "health endpoint started");

    serve_http1(
        listener,
        routes(health_state, max_header_lag, rpc_enabled),
        shutdown,
        Limits::DEFAULT,
    )
    .await;
    Ok(())
}

/// Serves `router` on HTTP/1 connections until `shutdown` resolves, then on
/// each connection still open until the request it is serving is answered.
///
/// HTTP/2 is not compiled in: a client that sends its preface is refused by
/// the HTTP/1 parser.
async fn serve_http1<F>(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: F,
    limits: Limits,
) where
    F: Future<Output = ()> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    // Set once accepting stops: every open connection then closes as soon as
    // the request it is serving, if any, has been answered.
    let (closing, closed) = watch::channel(false);
    let mut open = JoinSet::new();
    let mut shutdown = Box::pin(shutdown);

    loop {
        let (stream, _) = tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = open.join_next(), if !open.is_empty() => continue,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    tracing::warn!(target: "neo", %error, "health endpoint accept failed");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                }
            },
        };
        while open.try_join_next().is_some() {}
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            tracing::warn!(
                target: "neo",
                "health endpoint is serving {} connections; closing a new one",
                limits.max_connections
            );
            continue;
        };
        // axum Router is a tower service; hyper takes its own trait.
        let service = TowerToHyperService::new(router.clone());
        let mut closed = closed.clone();
        open.spawn(async move {
            let _slot = slot;
            let mut http = http1::Builder::new();
            // hyper checks the deadline with this timer, and refuses to
            // serve a connection at all when the deadline has none.
            http.timer(TokioTimer::new());
            http.header_read_timeout(limits.header_timeout);
            let mut connection = http.serve_connection(TokioIo::new(stream), service);
            tokio::select! {
                result = &mut connection => {
                    if let Err(error) = result {
                        tracing::debug!(target: "neo", %error, "health connection closed with an error");
                    }
                }
                _ = closed.changed() => {
                    Pin::new(&mut connection).graceful_shutdown();
                    let _ = connection.await;
                }
            }
        });
    }

    drop(listener);
    let _ = closing.send(true);
    let _ = tokio::time::timeout(limits.shutdown_grace, async {
        while open.join_next().await.is_some() {}
    })
    .await;
}

#[derive(Clone)]
struct HealthRouteCtx {
    state: Arc<RwLock<HealthState>>,
    max_header_lag: u32,
    rpc_enabled: bool,
}

fn height_sample_age(sampled_at: Option<Instant>, now: Instant) -> (Option<u128>, bool) {
    let age_ms = sampled_at
        .and_then(|at| now.checked_duration_since(at))
        .map(|age| age.as_millis());
    (
        age_ms,
        age_ms.is_some_and(|age| age <= HEIGHT_SAMPLE_MAX_AGE.as_millis()),
    )
}

async fn health_handler(State(ctx): State<HealthRouteCtx>) -> impl IntoResponse {
    let state = ctx.state.read().await.clone();
    let lag = state.header_height.saturating_sub(state.current_height);
    let (age_ms, fresh) = height_sample_age(state.height_sampled_at, Instant::now());
    let sample_status = if fresh {
        "fresh"
    } else if age_ms.is_some() {
        "stale"
    } else {
        "unavailable"
    };
    let lag_ok = ctx.max_header_lag == u32::MAX || (fresh && lag <= ctx.max_header_lag);
    let healthy = !state.is_shutting_down && !state.fatal_error && lag_ok;

    let status = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    // Heights and flags only: no filesystem paths or other host
    // details on an unauthenticated endpoint.
    let response = serde_json::json!({
        "healthy": healthy,
        "sample_status": sample_status,
        "sample_age_ms": age_ms,
        "shutting_down": state.is_shutting_down,
        "fatal_error": state.fatal_error,
        "current_height": state.current_height,
        "header_height": state.header_height,
        "lag": lag,
        "max_lag": (ctx.max_header_lag != u32::MAX).then_some(ctx.max_header_lag),
        "rpc_enabled": ctx.rpc_enabled,
    });
    (status, Json(response))
}

async fn metrics_handler(headers: axum::http::HeaderMap) -> impl IntoResponse {
    let openmetrics = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.contains("application/openmetrics-text"));
    let mut body = crate::ops::metrics::gather_prometheus();
    let content_type = if openmetrics {
        if !body.ends_with(b"\n") {
            body.push(b'\n');
        }
        body.extend_from_slice(b"# EOF\n");
        "application/openmetrics-text; version=1.0.0; charset=utf-8"
    } else {
        "text/plain; version=0.0.4; charset=utf-8"
    };
    ([(header::CONTENT_TYPE, content_type)], body)
}

async fn live_handler(State(ctx): State<HealthRouteCtx>) -> impl IntoResponse {
    let state = ctx.state.read().await;
    let live = !state.fatal_error && !state.is_shutting_down;
    let status = if live {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(serde_json::json!({
            "live": live,
            "fatal_error": state.fatal_error,
            "shutting_down": state.is_shutting_down,
        })),
    )
}

/// Health (`/health`, `/healthz`, `/ready`, `/readyz`), metrics (`/metrics`)
/// and liveness (`/live`, `/livez`) routes, GET only.
fn routes(
    health_state: Arc<RwLock<HealthState>>,
    max_header_lag: u32,
    rpc_enabled: bool,
) -> Router {
    let ctx = HealthRouteCtx {
        state: health_state,
        max_header_lag,
        rpc_enabled,
    };
    // `/ready` and `/readyz` are the spellings Kubernetes, Docker and most
    // load balancers document; all four return the same readiness document.
    Router::new()
        .route("/health", get(health_handler))
        .route("/healthz", get(health_handler))
        .route("/ready", get(health_handler))
        .route("/readyz", get(health_handler))
        .route("/metrics", get(metrics_handler))
        .route("/live", get(live_handler))
        .route("/livez", get(live_handler))
        .with_state(ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn health_state_defaults_correctly() {
        let state = HealthState::default();
        assert_eq!(state.current_height, 0);
        assert_eq!(state.header_height, 0);
    }

    #[tokio::test]
    async fn health_server_exits_on_shutdown_signal() {
        let health_state = Arc::new(RwLock::new(HealthState::default()));
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        let server = tokio::spawn(serve_health_with_state(
            std::net::SocketAddr::new(DEFAULT_BIND, 0), // port 0 for auto-assignment
            DEFAULT_MAX_HEADER_LAG,
            true,
            health_state,
            async move {
                let _ = shutdown_rx.await;
            },
        ));

        // Give server time to start
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Send shutdown signal
        let _ = shutdown_tx.send(());

        // Server should exit gracefully
        let result = tokio::time::timeout(tokio::time::Duration::from_secs(2), server).await;

        assert!(result.is_ok(), "Server should exit on shutdown signal");
    }

    /// Limits short enough to exercise in a test.
    const TEST_LIMITS: Limits = Limits {
        header_timeout: tokio::time::Duration::from_secs(1),
        max_connections: 2,
        shutdown_grace: tokio::time::Duration::from_secs(1),
    };

    /// A health listener on an ephemeral loopback port under `limits`; the
    /// returned sender stops it.
    async fn start_limited(
        limits: Limits,
    ) -> (
        std::net::SocketAddr,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind(std::net::SocketAddr::new(DEFAULT_BIND, 0))
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let routes = routes(
            Arc::new(RwLock::new(HealthState {
                height_sampled_at: Some(Instant::now()),
                ..HealthState::default()
            })),
            DEFAULT_MAX_HEADER_LAG,
            true,
        );
        let server = tokio::spawn(async move {
            serve_http1(
                listener,
                routes,
                async move {
                    let _ = shutdown_rx.await;
                },
                limits,
            )
            .await;
        });
        (address, shutdown_tx, server)
    }

    async fn stop(server: tokio::task::JoinHandle<()>) {
        tokio::time::timeout(tokio::time::Duration::from_secs(5), server)
            .await
            .expect("listener exits once asked")
            .expect("listener task");
    }

    /// Sends `request` over a fresh connection and reads the reply to its end.
    async fn exchange(address: std::net::SocketAddr, request: &[u8]) -> Vec<u8> {
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream.write_all(request).await.expect("send");
        read_closed(&mut stream).await
    }

    /// Reads until the peer closes the connection. A close taken with data
    /// still unread arrives as a reset on some platforms; it counts the same.
    async fn read_closed(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut reply = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => reply.extend_from_slice(&chunk[..read]),
            }
        }
        reply
    }

    const HEALTH_REQUEST: &[u8] =
        b"GET /healthz HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n";
    const STALLED_HEAD: &[u8] = b"GET /healthz HTTP/1.1\r\nHost: ";

    #[tokio::test]
    async fn a_stalled_request_head_is_closed_at_the_deadline() {
        let (address, shutdown_tx, server) = start_limited(TEST_LIMITS).await;

        let started = std::time::Instant::now();
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(STALLED_HEAD)
            .await
            .expect("send part of a request head");
        let reply = read_closed(&mut stream).await;
        assert!(
            reply.is_empty(),
            "closed before any route saw it: {:?}",
            String::from_utf8_lossy(&reply)
        );
        assert!(
            started.elapsed() >= TEST_LIMITS.header_timeout,
            "held until the deadline, not closed on arrival ({:?})",
            started.elapsed()
        );

        let _ = shutdown_tx.send(());
        stop(server).await;
    }

    #[tokio::test]
    async fn connections_over_the_cap_are_closed_without_being_read() {
        let (address, shutdown_tx, server) = start_limited(Limits {
            // The stalled connections below must outlast the test.
            header_timeout: tokio::time::Duration::from_secs(60),
            ..TEST_LIMITS
        })
        .await;

        // Two connections stall inside their request head: both slots are
        // taken for as long as they stay open.
        let mut stalled = Vec::new();
        for _ in 0..TEST_LIMITS.max_connections {
            let mut stream = tokio::net::TcpStream::connect(address)
                .await
                .expect("connect");
            stream.write_all(STALLED_HEAD).await.expect("stall");
            stalled.push(stream);
        }
        tokio::task::yield_now().await;

        // A third one is closed at once instead of waiting for a slot.
        let over = tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            exchange(address, HEALTH_REQUEST),
        )
        .await
        .expect("a connection over the cap is not left waiting");
        assert!(over.is_empty(), "closed without a reply: {over:?}");

        // The cap is released when a connection goes away.
        drop(stalled.pop());
        let served = tokio::time::timeout(tokio::time::Duration::from_secs(5), async {
            loop {
                let reply = exchange(address, HEALTH_REQUEST).await;
                if !reply.is_empty() {
                    break reply;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("a free slot is used");
        let served = String::from_utf8_lossy(&served);
        assert!(served.starts_with("HTTP/1.1 200"), "{served}");

        let _ = shutdown_tx.send(());
        stop(server).await;
    }

    #[tokio::test]
    async fn an_http2_connection_is_refused() {
        let (address, shutdown_tx, server) = start_limited(TEST_LIMITS).await;

        // The HTTP/2 connection preface, exactly as a client sends it.
        let reply = exchange(address, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await;
        let reply = String::from_utf8_lossy(&reply);
        // The preface is either answered with an HTTP/1 error or met with a
        // close. An HTTP/2-capable listener would answer with a SETTINGS
        // frame, which is neither.
        assert!(
            reply.is_empty() || reply.starts_with("HTTP/1.1 4"),
            "no upgrade, no HTTP/2 frames: {}",
            reply.escape_debug()
        );

        let _ = shutdown_tx.send(());
        stop(server).await;
    }

    #[test]
    fn bind_address_defaults_to_loopback_and_rejects_names() {
        assert!(DEFAULT_BIND.is_loopback());

        let loopback = resolve_bind("127.0.0.1", 9090).expect("loopback");
        assert!(loopback.ip().is_loopback());
        assert_eq!(loopback.port(), 9090);

        let exposed = resolve_bind("0.0.0.0", 9090).expect("any");
        assert!(!exposed.ip().is_loopback());
        assert!(
            resolve_bind("::1", 9090)
                .expect("v6 loopback")
                .ip()
                .is_loopback()
        );

        // Hostnames are refused so the listener never depends on a resolver.
        assert_eq!(max_header_lag(None), DEFAULT_MAX_HEADER_LAG);
        assert_eq!(max_header_lag(Some(20)), 20);
        assert!(
            max_header_lag(Some(0)) >= u32::MAX / 2,
            "0 disables the check"
        );

        assert!(resolve_bind("localhost", 9090).is_err());
        assert!(resolve_bind("", 9090).is_err());
    }

    async fn send_router_request(
        router: &Router,
        method: &str,
        path: &str,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let svc = router.clone();
        let req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .body(axum::body::Body::empty())
            .expect("request");
        let resp = hyper::service::Service::call(&TowerToHyperService::new(svc), req)
            .await
            .expect("service response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("body");
        (status, headers, bytes.to_vec())
    }

    #[test]
    fn height_sample_expiry_is_inclusive_and_rejects_future_samples() {
        let at = Instant::now();
        assert_eq!(height_sample_age(None, at), (None, false));
        assert_eq!(
            height_sample_age(Some(at + Duration::from_secs(1)), at),
            (None, false)
        );
        for seconds in [0, 4, 5, 6] {
            assert_eq!(
                height_sample_age(Some(at), at + Duration::from_secs(seconds)),
                (Some(u128::from(seconds) * 1_000), seconds <= 5)
            );
        }
    }

    #[tokio::test]
    async fn readiness_distinguishes_unsampled_from_genesis_without_affecting_liveness() {
        let state = Arc::new(RwLock::new(HealthState::default()));
        let router = routes(state.clone(), 20, true);
        let (status, _, bytes) = send_router_request(&router, "GET", "/readyz").await;
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, 503, "{body}");
        assert_eq!(body["sample_status"], "unavailable");
        assert!(body["sample_age_ms"].is_null());
        assert_eq!(send_router_request(&router, "GET", "/live").await.0, 200);
        state.write().await.height_sampled_at = Some(Instant::now());
        let (status, _, bytes) = send_router_request(&router, "GET", "/healthz").await;
        let observed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, 200);
        assert_eq!(observed["sample_status"], "fresh");
        assert_eq!(observed["current_height"], 0);
        assert_eq!(observed["header_height"], 0);
        state.write().await.height_sampled_at =
            Some(Instant::now() - HEIGHT_SAMPLE_MAX_AGE - Duration::from_secs(1));
        let (status, _, bytes) = send_router_request(&router, "GET", "/ready").await;
        let stale: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, 503);
        assert_eq!(stale["sample_status"], "stale");
        assert!(stale["sample_age_ms"].as_u64().unwrap() >= 6_000);
        assert_eq!(send_router_request(&router, "GET", "/livez").await.0, 200);
        let disabled = routes(state.clone(), max_header_lag(Some(0)), true);
        assert_eq!(
            send_router_request(&disabled, "GET", "/healthz").await.0,
            200
        );
        state.write().await.fatal_error = true;
        assert_eq!(
            send_router_request(&disabled, "GET", "/healthz").await.0,
            503
        );
        assert_eq!(send_router_request(&disabled, "GET", "/live").await.0, 503);
    }

    #[tokio::test]
    async fn health_routes_report_heights_but_no_host_paths() {
        let health_state = Arc::new(RwLock::new(HealthState {
            height_sampled_at: Some(Instant::now()),
            current_height: 1_000,
            header_height: 1_010,
            ..HealthState::default()
        }));
        let filter = routes(health_state.clone(), 20, true);

        for path in ["/health", "/healthz"] {
            let (status, _, bytes) = send_router_request(&filter, "GET", path).await;
            assert_eq!(status, 200, "{path}");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
            assert_eq!(body["healthy"], true, "{path}");
            assert_eq!(body["current_height"], 1_000);
            assert_eq!(body["lag"], 10);
            assert_eq!(body["rpc_enabled"], true);
            // The unauthenticated response must not describe the host.
            assert!(
                body.get("storage").is_none(),
                "{path} leaks the storage path"
            );
            let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
            assert!(!text.contains('\\') && !text.contains("/data"), "{path}");
        }

        // Lag beyond the ceiling flips the status code, not the payload shape.
        let lagging = routes(health_state.clone(), 5, true);
        let (status, _, _) = send_router_request(&lagging, "GET", "/health").await;
        assert_eq!(status.as_u16(), 503);

        // The readiness aliases that orchestrators document answer the same way.
        for path in ["/healthz", "/ready", "/readyz"] {
            let (status, _, bytes) = send_router_request(&lagging, "GET", path).await;
            assert_eq!(status.as_u16(), 503, "{path}");
            let body = String::from_utf8_lossy(&bytes);
            assert!(body.contains("\"healthy\":false"), "{path}: {body}");
        }

        // Liveness does not depend on the sync state: a lagging node is up.
        for router in [&filter, &lagging] {
            let (status, _, bytes) = send_router_request(router, "GET", "/live").await;
            assert_eq!(status, 200);
            assert!(String::from_utf8_lossy(&bytes).contains("\"live\":true"));
        }

        let (status, headers, bytes) = send_router_request(&filter, "GET", "/metrics").await;
        assert_eq!(status, 200);
        assert!(
            headers.get("content-type").is_some(),
            "metrics are served as text"
        );
        assert!(!bytes.is_empty() || crate::ops::metrics::gather_prometheus().is_empty());

        // Read-only endpoints: other methods and non-matching paths are refused.
        let (post_status, _, _) = send_router_request(&filter, "POST", "/health").await;
        assert_eq!(post_status.as_u16(), 405);
        let (unknown_status, _, _) =
            send_router_request(&filter, "GET", "/health/../etc/passwd").await;
        assert_ne!(unknown_status.as_u16(), 200);
    }

    #[tokio::test]
    async fn health_server_listens_only_on_the_requested_address() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let health_state = Arc::new(RwLock::new(HealthState {
            height_sampled_at: Some(Instant::now()),
            ..HealthState::default()
        }));
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        // Ask the OS for a free port, then dial exactly what the operator
        // configured: loopback only.
        let port = std::net::TcpListener::bind(std::net::SocketAddr::new(DEFAULT_BIND, 0))
            .expect("probe bind")
            .local_addr()
            .expect("probe address")
            .port();
        let bind = std::net::SocketAddr::new(DEFAULT_BIND, port);

        let server = tokio::spawn(serve_health_with_state(
            bind,
            DEFAULT_MAX_HEADER_LAG,
            false,
            health_state,
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        let mut stream = tokio::net::TcpStream::connect(bind)
            .await
            .expect("connect to the health listener");
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("send");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read");
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("\"rpc_enabled\":false"), "{response}");

        let _ = shutdown_tx.send(());
        let result = tokio::time::timeout(tokio::time::Duration::from_secs(2), server).await;
        assert!(result.is_ok(), "Server should exit on shutdown signal");
    }

    #[test]
    fn listener_addresses_open_the_cli_port_and_the_profile_port() {
        let pair = |address: &str, port: u16| Some((address.to_string(), port));

        // Nothing configured: no listener.
        assert!(listener_addresses(None, None).is_empty());

        assert_eq!(
            listener_addresses(pair("127.0.0.1", 8080), None),
            vec![("127.0.0.1".to_string(), 8080)]
        );
        assert_eq!(
            listener_addresses(None, pair("0.0.0.0", 9090)),
            vec![("0.0.0.0".to_string(), 9090)]
        );

        // A private health port next to the scraper's metrics port.
        assert_eq!(
            listener_addresses(pair("127.0.0.1", 8080), pair("0.0.0.0", 9090)),
            vec![
                ("127.0.0.1".to_string(), 8080),
                ("0.0.0.0".to_string(), 9090)
            ]
        );

        // The same socket twice is one listener; an address that is not an IP
        // never counts as a duplicate.
        assert_eq!(
            listener_addresses(pair("127.0.0.1", 9090), pair("127.0.0.1", 9090)).len(),
            1
        );
        assert_eq!(
            listener_addresses(pair("localhost", 9090), pair("127.0.0.1", 9090)).len(),
            2
        );
    }

    #[tokio::test]
    async fn health_server_reaps_completed_connections_across_repeated_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let health_state = Arc::new(RwLock::new(HealthState::default()));
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        let port = std::net::TcpListener::bind(std::net::SocketAddr::new(DEFAULT_BIND, 0))
            .expect("probe bind")
            .local_addr()
            .expect("probe address")
            .port();
        let bind = std::net::SocketAddr::new(DEFAULT_BIND, port);

        let server = tokio::spawn(serve_health_with_state(
            bind,
            DEFAULT_MAX_HEADER_LAG,
            false,
            health_state,
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        for _ in 0..5 {
            let mut stream = tokio::net::TcpStream::connect(bind)
                .await
                .expect("connect to health listener");
            stream
                .write_all(b"GET /live HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .expect("write");
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.expect("read");
            assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"));
        }

        let _ = shutdown_tx.send(());
        let result = tokio::time::timeout(tokio::time::Duration::from_secs(2), server).await;
        assert!(result.is_ok(), "Server should drain and exit promptly");
    }
}
