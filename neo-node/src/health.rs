//! Health endpoint for neo-node.
//!
//! Provides a simple, unauthenticated HTTP health check and Prometheus
//! metrics endpoint for monitoring. Because nothing gates these routes, the
//! listener binds loopback by default and only reports values a scraper needs.

pub const DEFAULT_MAX_HEADER_LAG: u32 = 300;
/// Default listener address: loopback only.
pub const DEFAULT_BIND: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
/// Port of the `[telemetry.metrics]` listener when the profile sets none.
pub const DEFAULT_METRICS_PORT: u16 = 9090;

/// The `(address, port)` pairs the health and metrics server listens on.
///
/// `cli` is the `--health-port` / `--health-bind` pair and `metrics` the enabled
/// `[telemetry.metrics]` section, both already resolved to an address and a port.
/// Both listeners open when they name different sockets, so a container can keep
/// its health check on a private port while a scraper reaches the profile's.
pub fn listener_addresses(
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
pub fn max_header_lag(configured: Option<u32>) -> u32 {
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
pub fn resolve_bind(address: &str, port: u16) -> Result<std::net::SocketAddr, String> {
    address
        .parse::<std::net::IpAddr>()
        .map(|ip| std::net::SocketAddr::new(ip, port))
        .map_err(|_| format!("invalid bind address '{address}'"))
}

#[derive(Debug, Clone, Default)]
pub struct HealthState {
    pub current_height: u32,
    pub header_height: u32,
    pub block_height: u32,
    pub peer_count: u32,
    pub mempool_size: u32,
    pub is_syncing: bool,
}

use std::future::Future;
use std::sync::Arc;
use tokio::sync::RwLock;
use warp::Filter;

/// Serves the health endpoint with shared runtime state until shutdown resolves.
pub async fn serve_health_with_state<F>(
    bind: std::net::SocketAddr,
    max_header_lag: u32,
    rpc_enabled: bool,
    health_state: Arc<RwLock<HealthState>>,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let (address, server) = warp::serve(routes(health_state, max_header_lag, rpc_enabled))
        .bind_with_graceful_shutdown(bind, async move {
            shutdown.await;
        });
    tracing::info!(target: "neo", %address, "health endpoint started");

    server.await;
    Ok(())
}

/// Health (`/health`, `/healthz`, `/ready`, `/readyz`), metrics (`/metrics`)
/// and liveness (`/live`) routes, GET only.
fn routes(
    health_state: Arc<RwLock<HealthState>>,
    max_header_lag: u32,
    rpc_enabled: bool,
) -> impl Filter<Extract = impl warp::reply::Reply, Error = warp::Rejection> + Clone {
    let health_state_filter = warp::any().map(move || health_state.clone());
    let max_lag_filter = warp::any().map(move || max_header_lag);
    let rpc_filter = warp::any().map(move || rpc_enabled);

    // `/ready` and `/readyz` are the spellings Kubernetes, Docker and most
    // load balancers document; all four return the same readiness document.
    let health_route = warp::get()
        .and(
            warp::path::param::<String>()
                .and(warp::path::end())
                .map(|name: String| {
                    matches!(name.as_str(), "health" | "healthz" | "ready" | "readyz")
                }),
        )
        .and(health_state_filter)
        .and(max_lag_filter)
        .and(rpc_filter)
        .and_then(
            |known: bool, state: Arc<RwLock<HealthState>>, max_lag: u32, rpc: bool| async move {
                if !known {
                    return Err(warp::reject::not_found());
                }
                let state = state.read().await;
                let lag = state.header_height.saturating_sub(state.current_height);
                let healthy = lag <= max_lag;

                let status = if healthy {
                    warp::http::StatusCode::OK
                } else {
                    warp::http::StatusCode::SERVICE_UNAVAILABLE
                };

                // Heights and flags only: no filesystem paths or other host
                // details on an unauthenticated endpoint.
                let response = serde_json::json!({
                    "healthy": healthy,
                    "current_height": state.current_height,
                    "header_height": state.header_height,
                    "lag": lag,
                    "max_lag": (max_lag != u32::MAX).then_some(max_lag),
                    "rpc_enabled": rpc,
                });

                Ok::<_, warp::Rejection>(warp::reply::with_status(
                    warp::reply::json(&response),
                    status,
                ))
            },
        );

    let metrics_route = warp::get().and(warp::path!("metrics")).map(|| {
        warp::reply::with_header(
            crate::metrics::gather_prometheus(),
            "content-type",
            "text/plain; version=0.0.4; charset=utf-8",
        )
    });

    // Liveness. `/healthz` is readiness, so a restart probe that uses it would
    // recycle a node for the whole time it is still synchronising.
    let live_route = warp::get()
        .and(warp::path!("live"))
        .map(|| warp::reply::json(&serde_json::json!({ "live": true })));

    health_route.or(metrics_route).or(live_route)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[tokio::test]
    async fn health_routes_report_heights_but_no_host_paths() {
        let health_state = Arc::new(RwLock::new(HealthState {
            current_height: 1_000,
            header_height: 1_010,
            ..HealthState::default()
        }));
        let filter = routes(health_state.clone(), 20, true);

        for path in ["/health", "/healthz"] {
            let response = warp::test::request().path(path).reply(&filter).await;
            assert_eq!(response.status(), 200, "{path}");
            let body: serde_json::Value = serde_json::from_slice(response.body()).expect("json");
            assert_eq!(body["healthy"], true, "{path}");
            assert_eq!(body["current_height"], 1_000);
            assert_eq!(body["lag"], 10);
            assert_eq!(body["rpc_enabled"], true);
            // The unauthenticated response must not describe the host.
            assert!(
                body.get("storage").is_none(),
                "{path} leaks the storage path"
            );
            let text = String::from_utf8_lossy(response.body()).to_ascii_lowercase();
            assert!(!text.contains('\\') && !text.contains("/data"), "{path}");
        }

        // Lag beyond the ceiling flips the status code, not the payload shape.
        let lagging = routes(health_state.clone(), 5, true);
        let response = warp::test::request().path("/health").reply(&lagging).await;
        assert_eq!(response.status().as_u16(), 503);

        // The readiness aliases that orchestrators document answer the same way.
        for path in ["/healthz", "/ready", "/readyz"] {
            let response = warp::test::request().path(path).reply(&lagging).await;
            assert_eq!(response.status().as_u16(), 503, "{path}");
            let body = String::from_utf8_lossy(response.body());
            assert!(body.contains("\"healthy\":false"), "{path}: {body}");
        }

        // Liveness does not depend on the sync state: a lagging node is up.
        for routes in [&filter, &lagging] {
            let response = warp::test::request().path("/live").reply(routes).await;
            assert_eq!(response.status(), 200);
            assert!(String::from_utf8_lossy(response.body()).contains("\"live\":true"));
        }

        let metrics = warp::test::request().path("/metrics").reply(&filter).await;
        assert_eq!(metrics.status(), 200);
        assert!(
            metrics.headers().get("content-type").is_some(),
            "metrics are served as text"
        );
        assert!(!metrics.body().is_empty() || crate::metrics::gather_prometheus().is_empty());

        // Read-only endpoints: other methods and non-matching paths are refused.
        // `path!` is an exact match, so sub-paths never fall through to a route.
        let post = warp::test::request()
            .method("POST")
            .path("/health")
            .reply(&filter)
            .await;
        assert_eq!(post.status().as_u16(), 405);
        let unknown = warp::test::request()
            .path("/health/../etc/passwd")
            .reply(&filter)
            .await;
        assert_ne!(unknown.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn health_server_listens_only_on_the_requested_address() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let health_state = Arc::new(RwLock::new(HealthState::default()));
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
}
