mod handler;
mod sessions;
mod signer_runtime;

pub use handler::{RpcCallback, RpcHandler, RpcMethodDescriptor, RpcRawCallback};
pub(crate) use handler::{protected_rpc_handler, rpc_handler};
pub use signer_runtime::RpcSignerRuntime;

use futures::{Stream, StreamExt};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use neo_system::NeoSystem;
use neo_wallets::Wallet;
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use prometheus::Counter;
use rustls::ServerConfig;
use std::sync::{LazyLock, OnceLock};
use tokio::{
    sync::{Semaphore, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::sleep,
};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};
use uuid::Uuid;

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::routes::{
    BasicAuth, HttpGate, build_discovery_and_mcp_routes, build_rate_limiter, build_rpc_routes,
    build_ws_route,
};
use super::rpc_error::RpcError;
use super::rpc_server_oracle::OracleResponseSubmitter;
use super::rpc_server_privacy::EncryptedTransactionSubmitter;
use super::rpc_server_settings::RpcServerConfig;
use super::session::Session;
use crate::rpc_transport::{
    DEFAULT_MAX_CONCURRENT_HEAVY_RPCS, DEFAULT_MAX_WS_CONNECTIONS,
    DEFAULT_MAX_WS_CONNECTIONS_PER_IP, HeavyCallLimiter, PlainConnection, RpcConnection,
    TlsConnection, WsConnectionLimiter, bind_listener, log_join_error, spawn_accept_loop,
};
use axum::Router;
use tower_http::compression::CompressionLayer;

/// Type alias for wallet change callback to reduce complexity.
pub(crate) type WalletChangeCallback = Arc<dyn Fn(Option<Arc<dyn Wallet>>) + Send + Sync>;

pub(crate) static RPC_REQ_TOTAL: LazyLock<Counter> = LazyLock::new(|| {
    let counter =
        Counter::new("neo_rpc_requests_total", "Total RPC requests").unwrap_or_else(|_| {
            Counter::new("neo_rpc_requests_total_invalid", "Invalid")
                .expect("fallback counter creation should never fail")
        });
    if let Err(err) = prometheus::register(Box::new(counter.clone())) {
        warn!("Failed to register neo_rpc_requests_total: {err}");
    }
    counter
});
pub(crate) static RPC_ERR_TOTAL: LazyLock<Counter> = LazyLock::new(|| {
    let counter = Counter::new("neo_rpc_errors_total", "Total RPC errors").unwrap_or_else(|_| {
        Counter::new("neo_rpc_errors_total_invalid", "Invalid")
            .expect("fallback counter creation should never fail")
    });
    if let Err(err) = prometheus::register(Box::new(counter.clone())) {
        warn!("Failed to register neo_rpc_errors_total: {err}");
    }
    counter
});
pub(crate) static RPC_CIDR_DENIED_TOTAL: LazyLock<Counter> = LazyLock::new(|| {
    let counter = Counter::new(
        "neo_rpc_cidr_denied_total",
        "Total RPC HTTP requests rejected by the peer IP/CIDR allowlist",
    )
    .unwrap_or_else(|_| {
        Counter::new("neo_rpc_cidr_denied_total_invalid", "Invalid")
            .expect("fallback counter creation should never fail")
    });
    if let Err(err) = prometheus::register(Box::new(counter.clone())) {
        warn!("Failed to register neo_rpc_cidr_denied_total: {err}");
    }
    counter
});
pub(crate) static RPC_AUTH_FAILED_TOTAL: LazyLock<Counter> = LazyLock::new(|| {
    let counter = Counter::new(
        "neo_rpc_auth_failed_total",
        "Total RPC HTTP requests rejected for missing or invalid BasicAuth credentials",
    )
    .unwrap_or_else(|_| {
        Counter::new("neo_rpc_auth_failed_total_invalid", "Invalid")
            .expect("fallback counter creation should never fail")
    });
    if let Err(err) = prometheus::register(Box::new(counter.clone())) {
        warn!("Failed to register neo_rpc_auth_failed_total: {err}");
    }
    counter
});
pub(crate) static RPC_DISABLED_METHOD_DENIED_TOTAL: LazyLock<Counter> = LazyLock::new(|| {
    let counter = Counter::new(
        "neo_rpc_disabled_method_denied_total",
        "Total JSON-RPC calls rejected because the requested method is disabled",
    )
    .unwrap_or_else(|_| {
        Counter::new("neo_rpc_disabled_method_denied_total_invalid", "Invalid")
            .expect("fallback counter creation should never fail")
    });
    if let Err(err) = prometheus::register(Box::new(counter.clone())) {
        warn!("Failed to register neo_rpc_disabled_method_denied_total: {err}");
    }
    counter
});
pub(crate) static RPC_TX_ACCEPTED_TOTAL: LazyLock<Counter> = LazyLock::new(|| {
    let counter = Counter::new(
        "neo_rpc_tx_accepted_total",
        "Total raw transactions accepted via sendrawtransaction",
    )
    .unwrap_or_else(|_| {
        Counter::new("neo_rpc_tx_accepted_total_invalid", "Invalid")
            .expect("fallback counter creation should never fail")
    });
    if let Err(err) = prometheus::register(Box::new(counter.clone())) {
        warn!("Failed to register neo_rpc_tx_accepted_total: {err}");
    }
    counter
});
pub(crate) static RPC_TX_REJECTED_TOTAL: LazyLock<Counter> = LazyLock::new(|| {
    let counter = Counter::new(
        "neo_rpc_tx_rejected_total",
        "Total raw transactions rejected via sendrawtransaction",
    )
    .unwrap_or_else(|_| {
        Counter::new("neo_rpc_tx_rejected_total_invalid", "Invalid")
            .expect("fallback counter creation should never fail")
    });
    if let Err(err) = prometheus::register(Box::new(counter.clone())) {
        warn!("Failed to register neo_rpc_tx_rejected_total: {err}");
    }
    counter
});

/// Serves `routes` over HTTP/1 on the connections `connections` yields until
/// `shutdown_rx` fires, then on each connection still open until the request
/// it is serving is answered. The task ends once every connection has closed.
///
/// HTTP/2 is not compiled in: a client that sends its preface is refused by
/// the HTTP/1 parser, and no HTTP/2 state exists to attack.
///
/// Every request goes through the admission gate bound to its connection's
/// peer address (R-7(d)), so handlers that create iterator sessions can
/// enforce per-client quotas without access to the HTTP request. `accept_task`,
/// the detached accept loop, is aborted with the server.
fn serve_connections<C, I>(
    connections: I,
    routes: Router,
    gate: Arc<HttpGate>,
    settings: &RpcServerConfig,
    shutdown_rx: oneshot::Receiver<()>,
    accept_task: Option<JoinHandle<()>>,
) -> JoinHandle<()>
where
    C: RpcConnection,
    I: Stream<Item = io::Result<C>> + Send + 'static,
{
    // `0` switches the deadline for a request head off, as it always has.
    let header_timeout =
        (settings.request_headers_timeout > 0).then(|| settings.request_headers_timeout_duration());

    tokio::spawn(async move {
        let mut connections = std::pin::pin!(connections);
        let mut shutdown_rx = shutdown_rx;
        // Set once accepting stops: every open connection then closes as soon
        // as the request it is serving, if any, has been answered.
        let (closing, closed) = watch::channel(false);
        let mut open: JoinSet<()> = JoinSet::new();

        loop {
            while open.try_join_next().is_some() {}
            let connection = tokio::select! {
                _ = &mut shutdown_rx => break,
                Some(_) = open.join_next(), if !open.is_empty() => continue,
                connection = connections.next() => match connection {
                    Some(Ok(connection)) => connection,
                    Some(Err(error)) => {
                        debug!(target: "neo::rpc", %error, "RPC connection failed before it was served");
                        continue;
                    }
                    None => break,
                },
            };
            let remote_addr = connection.remote_addr();
            let permit_handle = connection.permit_handle();
            let gate = Arc::clone(&gate);
            let routes = routes.clone();
            let mut closed = closed.clone();
            open.spawn(async move {
                let service = service_fn(move |mut request: hyper::Request<Incoming>| {
                    request.extensions_mut().insert(permit_handle.clone());
                    Arc::clone(&gate).serve_scoped(remote_addr, request, routes.clone())
                });
                // Slow-loris bound: the request head must arrive within the
                // window, or the connection is dropped.
                let mut http = hyper::server::conn::http1::Builder::new();
                // hyper checks the deadline with this timer, and refuses to
                // serve a connection at all when the deadline has none.
                http.timer(hyper_util::rt::TokioTimer::new());
                http.header_read_timeout(header_timeout);
                // A WebSocket upgrade (`/ws`) only completes on a connection
                // that hyper may hand over to the upgraded protocol.
                let mut connection = http
                    .serve_connection(TokioIo::new(connection), service)
                    .with_upgrades();
                tokio::select! {
                    result = &mut connection => {
                        if let Err(error) = result {
                            debug!(target: "neo::rpc", %remote_addr, %error, "RPC connection closed with an error");
                        }
                    }
                    _ = closed.changed() => {
                        std::pin::Pin::new(&mut connection).graceful_shutdown();
                        let _ = connection.await;
                    }
                }
            });
        }

        if let Some(accept_task) = accept_task {
            accept_task.abort();
        }
        let _ = closing.send(true);
        while open.join_next().await.is_some() {}
    })
}

/// JSON-RPC and WebSocket server hosting Neo node endpoints.
pub struct RpcServer {
    system: Arc<NeoSystem>,
    pub(crate) preflight_timeouts: super::exchange_api::preflight::Timeouts,
    pub(crate) version_lists: OnceLock<super::rpc_server_node::VersionLists>,
    pub(crate) storage_contract_id: RwLock<Option<super::rpc_server_blockchain::CachedContractId>>,
    pub(crate) storage_contract_ids:
        RwLock<Option<super::rpc_server_blockchain::CachedStorageContractIds>>,
    pub(crate) contract_states: RwLock<Option<super::rpc_server_blockchain::CachedContractStates>>,
    pub(crate) candidates: RwLock<Option<Arc<super::rpc_server_blockchain::CachedCandidates>>>,
    pub(crate) next_block_validators:
        RwLock<Option<Arc<super::rpc_server_blockchain::CachedNextBlockValidators>>>,
    pub(crate) native_contracts:
        RwLock<Option<Arc<super::rpc_server_blockchain::CachedNativeContracts>>>,
    pub(crate) committee: RwLock<Option<Arc<super::rpc_server_blockchain::CachedCommitteeJson>>>,
    pub(crate) state_roots: RwLock<Option<super::rpc_server_state::CachedStateRoots>>,
    pub(crate) native_token_deployments:
        super::rpc_server_tokens_tracker::NativeTokenDeploymentCache,
    pub(crate) asset_metadata_cache: super::rpc_server_tokens_tracker::AssetMetadataCache,
    settings: RpcServerConfig,
    handler_lookup: Arc<RwLock<HashMap<String, Arc<RpcHandler>>>>,
    started: bool,
    wallet: Arc<RwLock<Option<Arc<dyn Wallet>>>>,
    wallet_change_callback: Option<WalletChangeCallback>,
    signer_runtime: Option<RpcSignerRuntime>,
    /// Host-side encrypted transaction submitter, installed only when privacy
    /// mode is explicitly enabled in node configuration. While `None` the
    /// encrypted submission endpoint is not registered at all.
    privacy_submitter: Option<Arc<dyn EncryptedTransactionSubmitter>>,
    /// Host-side oracle response submitter, installed when `OracleService` is active.
    oracle_submitter: Option<Arc<dyn OracleResponseSubmitter>>,
    /// Per-session mutexes inside a sharded `DashMap` (paired with immutable
    /// `client_key` for lock-free per-client quota accounting) so a slow iterator
    /// traversal on one session never blocks requests on unrelated sessions.
    sessions: Arc<dashmap::DashMap<Uuid, (String, Arc<Mutex<Session>>)>>,
    /// Serializes quota accounting (`max_sessions` / `max_sessions_per_client`) on session insert.
    session_insert_lock: Arc<Mutex<()>>,
    server_task: Option<JoinHandle<()>>,
    /// Address the listener is bound to while the server is started.
    local_addr: Option<SocketAddr>,
    shutdown_signal: Option<oneshot::Sender<()>>,
    session_purge_task: Option<JoinHandle<()>>,
    session_purge_shutdown: Option<oneshot::Sender<()>>,
    self_handle: Option<Weak<RwLock<Self>>>,
    /// WebSocket event bridge for real-time subscriptions
    ws_bridge: Option<Arc<super::ws::WsEventBridge>>,
    /// WebSocket subscription manager
    ws_subscription_mgr: Option<Arc<super::ws::SubscriptionManager>>,
    /// AI-Agent session-key policy vault (deny-all until sessions are registered).
    policy_vault: Arc<neo_keystore::signing::PolicyVault>,
    #[cfg(test)]
    policy_vault_now_override_ms: Arc<std::sync::atomic::AtomicI64>,
    /// Shared per-IP dynamic rate limiter reused across HTTP gate, routes, and `/mcp`.
    rate_limiter: Option<Arc<super::middleware::GovernorRateLimiter>>,
    /// Shared heavy-RPC concurrency limiter protecting CPU/MDBX across HTTP and `/mcp`.
    heavy_rpc_limiter: Arc<HeavyCallLimiter>,
    /// Emergency SRE flag shedding expensive state-scan RPCs during overload crises.
    emergency_shed_expensive: Arc<std::sync::atomic::AtomicBool>,
    /// Whether `DeferredRelayService` is active (reflected in `/openapi.json` & `/llms.txt`).
    deferred_relay_enabled: bool,
    /// Optional AI-first autonomous ops bridge exposed via MCP 2.0.
    #[cfg(feature = "mcp")]
    mcp_ai_bridge: Arc<RwLock<Option<Arc<dyn crate::mcp::McpAiOpsBridge>>>>,
    /// Optional SHA-256 digest of the capability token required for `neo_ai_propose_defense`.
    #[cfg(feature = "mcp")]
    mcp_capability_digest: Arc<RwLock<Option<[u8; 32]>>>,
}

impl std::fmt::Debug for RpcServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcServer")
            .field("settings", &self.settings)
            .field("started", &self.started)
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl RpcServer {
    /// Creates an [`RpcServer`] bound to `system` with the given `settings`.
    pub fn new(system: Arc<NeoSystem>, settings: RpcServerConfig) -> Self {
        let rate_limiter = build_rate_limiter(&settings);
        Self {
            system,
            preflight_timeouts: Default::default(),
            version_lists: OnceLock::new(),
            storage_contract_id: RwLock::new(None),
            storage_contract_ids: RwLock::new(None),
            contract_states: RwLock::new(None),
            candidates: RwLock::new(None),
            next_block_validators: RwLock::new(None),
            native_contracts: RwLock::new(None),
            committee: RwLock::new(None),
            state_roots: RwLock::new(None),
            native_token_deployments: Default::default(),
            asset_metadata_cache: Default::default(),
            settings,
            handler_lookup: Arc::new(RwLock::new(HashMap::new())),
            started: false,
            wallet: Arc::new(RwLock::new(None)),
            wallet_change_callback: None,
            signer_runtime: None,
            privacy_submitter: None,
            oracle_submitter: None,
            sessions: Arc::new(dashmap::DashMap::new()),
            session_insert_lock: Arc::new(Mutex::new(())),
            server_task: None,
            local_addr: None,
            shutdown_signal: None,
            session_purge_task: None,
            session_purge_shutdown: None,
            self_handle: None,
            ws_bridge: None,
            ws_subscription_mgr: None,
            policy_vault: Arc::new(neo_keystore::signing::PolicyVault::new()),
            #[cfg(test)]
            policy_vault_now_override_ms: Arc::new(std::sync::atomic::AtomicI64::new(-1)),
            rate_limiter,
            heavy_rpc_limiter: Arc::new(HeavyCallLimiter::new(DEFAULT_MAX_CONCURRENT_HEAVY_RPCS)),
            emergency_shed_expensive: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            deferred_relay_enabled: false,
            #[cfg(feature = "mcp")]
            mcp_ai_bridge: Arc::new(RwLock::new(None)),
            #[cfg(feature = "mcp")]
            mcp_capability_digest: Arc::new(RwLock::new(None)),
        }
    }

    /// Returns the shared per-IP dynamic rate limiter, if rate limiting is enabled.
    #[must_use]
    pub fn rate_limiter(&self) -> Option<Arc<super::middleware::GovernorRateLimiter>> {
        self.rate_limiter.clone()
    }

    pub(crate) fn heavy_rpc_limiter(&self) -> Arc<HeavyCallLimiter> {
        Arc::clone(&self.heavy_rpc_limiter)
    }

    /// Returns the shared adaptive heavy-RPC concurrency limiter.
    #[must_use]
    pub fn heavy_call_limiter(&self) -> Arc<HeavyCallLimiter> {
        Arc::clone(&self.heavy_rpc_limiter)
    }

    /// Enables or disables emergency shedding of expensive state-scan RPC methods
    /// (`findstates`, `debugtrace*`, `traverseiterator`).
    pub fn set_emergency_shed_expensive(&self, shed: bool) {
        self.emergency_shed_expensive
            .store(shed, std::sync::atomic::Ordering::Release);
    }

    /// Returns whether emergency shedding of expensive RPC methods is active.
    #[must_use]
    pub fn is_emergency_shed_expensive(&self) -> bool {
        self.emergency_shed_expensive
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Returns `(total_requests, total_errors, active_ws_sessions)` for AI perception telemetry.
    #[must_use]
    pub fn rpc_telemetry_counts(&self) -> (u64, u64, usize) {
        let ws = self.ws_bridge.as_ref().map_or(0, |b| b.receiver_count());
        (RPC_REQ_TOTAL.get() as u64, RPC_ERR_TOTAL.get() as u64, ws)
    }

    /// Attaches an optional MCP 2.0 AI operations bridge and capability token SHA-256 digest.
    #[cfg(feature = "mcp")]
    pub fn set_mcp_ai_bridge(
        &self,
        bridge: Option<Arc<dyn crate::mcp::McpAiOpsBridge>>,
        capability_token_sha256: Option<[u8; 32]>,
    ) {
        *self.mcp_ai_bridge.write() = bridge;
        *self.mcp_capability_digest.write() = capability_token_sha256;
    }

    /// Returns the currently attached MCP 2.0 AI operations bridge, if any.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn mcp_ai_bridge(&self) -> Option<Arc<dyn crate::mcp::McpAiOpsBridge>> {
        self.mcp_ai_bridge.read().clone()
    }

    /// Verifies a presented `X-Neo-Agent-Capability` token in constant time against the
    /// configured SHA-256 digest. Always returns `false` when unconfigured or empty.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn verify_mcp_capability_token(&self, presented: Option<&str>) -> bool {
        let Some(token) = presented.filter(|s| !s.trim().is_empty()) else {
            return false;
        };
        let Some(expected) = *self.mcp_capability_digest.read() else {
            return false;
        };
        let actual = neo_cryptography::Crypto::sha256(token.as_bytes());
        neo_cryptography::ct_hash_slice_eq(&actual, &expected)
    }

    /// Returns the active server configuration.
    #[must_use]
    pub const fn settings(&self) -> &RpcServerConfig {
        &self.settings
    }

    /// Replaces the server configuration.
    pub fn update_settings(&mut self, settings: RpcServerConfig) {
        self.rate_limiter = build_rate_limiter(&settings);
        self.settings = settings;
    }

    /// Returns the attached [`NeoSystem`] instance.
    #[must_use]
    pub fn system(&self) -> Arc<NeoSystem> {
        Arc::clone(&self.system)
    }

    /// Borrows the attached [`NeoSystem`] without bumping its `Arc` refcount.
    #[inline]
    pub(crate) fn system_ref(&self) -> &NeoSystem {
        &self.system
    }

    /// Returns the server's AI-Agent [`PolicyVault`](neo_keystore::signing::PolicyVault).
    #[must_use]
    pub fn policy_vault(&self) -> Arc<neo_keystore::signing::PolicyVault> {
        Arc::clone(&self.policy_vault)
    }

    /// Replaces the server's AI-Agent [`PolicyVault`](neo_keystore::signing::PolicyVault).
    pub fn set_policy_vault(&mut self, vault: Arc<neo_keystore::signing::PolicyVault>) {
        self.policy_vault = vault;
    }

    /// Returns the authoritative server clock (Unix ms) used by [`PolicyVault`].
    #[must_use]
    pub fn policy_vault_now_ms(&self) -> i64 {
        #[cfg(test)]
        {
            let override_ms = self
                .policy_vault_now_override_ms
                .load(std::sync::atomic::Ordering::Acquire);
            if override_ms >= 0 {
                return override_ms;
            }
        }
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0)
    }

    /// Overrides the server's [`PolicyVault`] clock for deterministic unit tests.
    #[cfg(test)]
    pub fn set_policy_vault_now_ms_for_test(&self, now_ms: i64) {
        self.policy_vault_now_override_ms
            .store(now_ms, std::sync::atomic::Ordering::Release);
    }

    /// Enable WebSocket subscriptions
    ///
    /// Creates and returns an event bridge that can be used to push events
    /// to connected WebSocket clients. Call this before `start_rpc_server`.
    ///
    /// # Arguments
    /// * `capacity` - Buffer capacity for the broadcast channel
    ///
    /// # Returns
    /// The event bridge that should be used to publish events
    pub fn enable_websocket(&mut self, capacity: usize) -> Arc<super::ws::WsEventBridge> {
        let bridge = Arc::new(super::ws::WsEventBridge::new(capacity));
        let subscription_mgr = Arc::new(super::ws::SubscriptionManager::new());
        self.ws_bridge = Some(Arc::clone(&bridge));
        self.ws_subscription_mgr = Some(subscription_mgr);
        bridge
    }

    /// Get the WebSocket event bridge if enabled
    #[must_use]
    pub fn ws_bridge(&self) -> Option<Arc<super::ws::WsEventBridge>> {
        self.ws_bridge.clone()
    }

    /// Check if WebSocket is enabled
    #[must_use]
    pub const fn is_websocket_enabled(&self) -> bool {
        self.ws_bridge.is_some()
    }

    /// Address the RPC listener is bound to, once started. With `port: 0`
    /// this is the only way to learn the port the OS assigned.
    #[must_use]
    pub const fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Check the transport required for RPC Basic auth. A profile preview can
    /// check for a configured certificate. A listener must use loaded TLS.
    pub fn validate_auth_transport(
        bind_address: IpAddr,
        rpc_user: &str,
        tls_enabled: bool,
    ) -> Result<(), RpcError> {
        if !rpc_user.trim().is_empty() && !bind_address.is_loopback() && !tls_enabled {
            return Err(RpcError::new(
                -32603,
                format!(
                    "Authenticated RPC on non-loopback address {bind_address} requires TLS. \
                     Set rpc.tls_cert_file (JSON SslCert) or --rpc-tls-cert to a PEM file \
                     containing the certificate chain and private key, or bind RPC to 127.0.0.1 or ::1."
                ),
                None,
            ));
        }
        Ok(())
    }

    /// Starts the HTTP/HTTPS RPC listener and background session cleanup task.
    pub fn start_rpc_server(
        &mut self,
        handle: Weak<RwLock<Self>>,
        tls_config: Option<Arc<ServerConfig>>,
    ) -> Result<(), RpcError> {
        if self.started {
            return Ok(());
        }

        Self::validate_auth_transport(
            self.settings.bind_address,
            &self.settings.rpc_user,
            tls_config.is_some(),
        )?;
        self.self_handle = Some(handle.clone());

        let auth = Arc::new(BasicAuth::from_settings(&self.settings));
        let connection_limiter = Arc::new(Semaphore::new(
            self.settings.max_concurrent_connections.max(1),
        ));
        let address = SocketAddr::new(self.settings.bind_address, self.settings.port);
        let routes = self.build_rpc_filter(handle.clone(), Arc::clone(&auth), tls_config.is_some());
        // R-9: admission limit, dynamic per-IP throttle, and Basic auth run on
        // the request head, ahead of the routes and therefore ahead of any body read or parse.
        let gate = Arc::new(
            HttpGate::new(auth, &self.settings).with_rate_limiter(self.rate_limiter.clone()),
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (task, bound_addr) = match tls_config {
            Some(tls_config) => self.spawn_tls_server_task(
                address,
                tls_config,
                connection_limiter,
                routes,
                gate,
                shutdown_rx,
            )?,
            None => self.spawn_plain_server_task(
                address,
                connection_limiter,
                routes,
                gate,
                shutdown_rx,
            )?,
        };

        info!("RPC server bound on {bound_addr}");

        self.shutdown_signal = Some(shutdown_tx);
        self.server_task = Some(task);
        self.local_addr = Some(bound_addr);
        self.started = true;

        self.spawn_session_purge_task(handle);
        info!(
            "Starting RPC server on {}:{} (network {})",
            self.settings.bind_address, self.settings.port, self.settings.network
        );
        Ok(())
    }

    fn build_rpc_filter(
        &self,
        handle: Weak<RwLock<Self>>,
        auth: Arc<Option<BasicAuth>>,
        tls_enabled: bool,
    ) -> Router {
        let disabled_methods: Arc<HashSet<String>> = Arc::new(
            self.settings
                .disabled_methods
                .iter()
                .map(|name| name.to_ascii_lowercase())
                .collect(),
        );
        let rate_limiter = self.rate_limiter.clone();
        let rpc_routes = build_rpc_routes(
            handle.clone(),
            Arc::downgrade(&self.system),
            Arc::clone(&disabled_methods),
            Arc::clone(&auth),
            self.settings.clone(),
            rate_limiter.clone(),
        )
        .layer(CompressionLayer::new());
        let discovery_and_mcp = build_discovery_and_mcp_routes(
            handle,
            disabled_methods,
            Arc::clone(&auth),
            env!("CARGO_PKG_VERSION"),
            self.settings.max_request_body_size as u64,
            rate_limiter,
            crate::openapi::DiscoveryCapabilities {
                mcp: self.settings.enable_mcp,
                experimental: self.settings.enable_experimental_methods,
                deferred_relay: self.deferred_relay_enabled,
            },
        );
        let base_routes = rpc_routes.merge(discovery_and_mcp);

        // Combine RPC routes with WebSocket route if enabled
        if let (Some(bridge), Some(subscription_mgr)) = (&self.ws_bridge, &self.ws_subscription_mgr)
        {
            info!("WebSocket subscriptions enabled at /ws");
            let ws_limiter = WsConnectionLimiter::new(
                DEFAULT_MAX_WS_CONNECTIONS,
                DEFAULT_MAX_WS_CONNECTIONS_PER_IP,
            );
            let ws_route = build_ws_route(
                Arc::clone(bridge),
                Arc::clone(subscription_mgr),
                auth,
                ws_limiter,
                tls_enabled,
            );
            base_routes.merge(ws_route)
        } else {
            base_routes
        }
    }

    fn spawn_tls_server_task(
        &self,
        address: SocketAddr,
        tls_config: Arc<ServerConfig>,
        connection_limiter: Arc<Semaphore>,
        routes: Router,
        gate: Arc<HttpGate>,
        shutdown_rx: oneshot::Receiver<()>,
    ) -> Result<(JoinHandle<()>, SocketAddr), RpcError> {
        if self.settings.trusted_authorities.is_empty() {
            info!("RPC TLS enabled (client certificates optional)");
        } else {
            info!(
                "RPC TLS enabled with {} trusted authorities",
                self.settings.trusted_authorities.len()
            );
        }

        let (listener, bound_addr) =
            bind_listener(address, "RPC TLS").map_err(|msg| RpcError::new(-32603, msg, None))?;

        let tls_acceptor = TlsAcceptor::from(tls_config);
        let keepalive = self.settings.keep_alive_timeout_duration();
        // R12: handshakes run on detached tasks with a deadline so one
        // stalled client (TCP connect without ClientHello) cannot block
        // the accept loop and every other client behind it.
        const TLS_HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
        let (conn_tx, conn_rx) =
            futures::channel::mpsc::unbounded::<Result<TlsConnection, io::Error>>();
        let accept_loop = spawn_accept_loop(
            listener,
            connection_limiter,
            keepalive,
            "RPC TLS",
            move |stream, remote_addr, permit| {
                let tls_acceptor = tls_acceptor.clone();
                let conn_tx = conn_tx.clone();
                tokio::spawn(async move {
                    match tokio::time::timeout(TLS_HANDSHAKE_DEADLINE, tls_acceptor.accept(stream))
                        .await
                    {
                        Ok(Ok(tls_stream)) => {
                            let conn = TlsConnection::new(tls_stream, remote_addr, permit);
                            // If the receiver is gone (server shutting
                            // down) `conn` drops here, releasing the permit.
                            let _ = conn_tx.unbounded_send(Ok(conn));
                        }
                        Ok(Err(err)) => {
                            warn!("RPC TLS handshake failed for {remote_addr}: {err}");
                        }
                        Err(_) => {
                            debug!("RPC TLS handshake timed out for {remote_addr}");
                        }
                    }
                });
            },
        );
        let task = serve_connections(
            conn_rx,
            routes,
            gate,
            &self.settings,
            shutdown_rx,
            Some(accept_loop),
        );
        Ok((task, bound_addr))
    }

    fn spawn_plain_server_task(
        &self,
        address: SocketAddr,
        connection_limiter: Arc<Semaphore>,
        routes: Router,
        gate: Arc<HttpGate>,
        shutdown_rx: oneshot::Receiver<()>,
    ) -> Result<(JoinHandle<()>, SocketAddr), RpcError> {
        let (listener, bound_addr) =
            bind_listener(address, "RPC").map_err(|msg| RpcError::new(-32603, msg, None))?;

        let keepalive = self.settings.keep_alive_timeout_duration();
        let (conn_tx, conn_rx) =
            futures::channel::mpsc::unbounded::<Result<PlainConnection, io::Error>>();
        let accept_loop = spawn_accept_loop(
            listener,
            connection_limiter,
            keepalive,
            "RPC",
            move |stream, remote_addr, permit| {
                let conn = PlainConnection::new(stream, remote_addr, permit);
                // If the receiver is gone (server shutting down) `conn` drops
                // here, releasing the permit.
                let _ = conn_tx.unbounded_send(Ok(conn));
            },
        );
        let task = serve_connections(
            conn_rx,
            routes,
            gate,
            &self.settings,
            shutdown_rx,
            Some(accept_loop),
        );
        Ok((task, bound_addr))
    }

    fn spawn_session_purge_task(&mut self, handle: Weak<RwLock<Self>>) {
        // Background purge of expired sessions to avoid leaks when clients drop without cleanup.
        if !self.session_enabled() {
            return;
        }
        let interval_secs = self.settings.session_expiration_time.max(1) / 2;
        // Poll at least every 5s so surviving sessions release stale MDBX read pins promptly.
        let interval = Duration::from_secs(interval_secs.clamp(1, 5));
        let (purge_tx, mut purge_rx) = oneshot::channel();
        let purge_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = sleep(interval) => {
                        if let Some(server_arc) = handle.upgrade() {
                            if let Some(server) = server_arc.try_read() {
                                server.purge_expired_sessions();
                            }
                        } else {
                            break;
                        }
                    }
                    _ = &mut purge_rx => break,
                }
            }
        });
        self.session_purge_shutdown = Some(purge_tx);
        self.session_purge_task = Some(purge_task);
    }

    /// Stops the RPC listener, awaits background server and session-purge tasks
    /// up to `timeout`, clears active sessions, and detaches the wallet.
    pub async fn stop_rpc_server_async(&mut self, timeout: std::time::Duration) {
        if !self.started {
            return;
        }
        if let Some(tx) = self.shutdown_signal.take() {
            let _ = tx.send(());
        }
        let server_task = self.server_task.take();
        if let Some(tx) = self.session_purge_shutdown.take() {
            let _ = tx.send(());
        }
        let purge_task = self.session_purge_task.take();

        self.sessions.clear();
        self.set_wallet(None);
        info!("Stopping RPC server for network {}", self.settings.network);
        self.local_addr = None;
        self.started = false;

        let deadline = tokio::time::Instant::now() + timeout;
        if let Some(mut handle) = server_task {
            match tokio::time::timeout_at(deadline, &mut handle).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => log_join_error(err),
                Err(_) => {
                    warn!("RPC server listener shutdown timed out; aborting task");
                    handle.abort();
                }
            }
        }
        if let Some(mut handle) = purge_task {
            match tokio::time::timeout_at(deadline, &mut handle).await {
                Ok(_) => {}
                Err(_) => handle.abort(),
            }
        }
    }

    /// Stops the RPC listener, clears active sessions, and detaches the wallet.
    pub fn stop_rpc_server(&mut self) {
        if !self.started {
            return;
        }

        if let Some(tx) = self.shutdown_signal.take() {
            let _ = tx.send(());
        }

        if let Some(handle) = self.server_task.take() {
            tokio::spawn(async move {
                if let Err(err) = handle.await {
                    log_join_error(err);
                }
            });
        }

        if let Some(tx) = self.session_purge_shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.session_purge_task.take() {
            tokio::spawn(async move {
                let _ = handle.await;
            });
        }

        // Drop any lingering sessions to avoid carrying over state across restarts.
        self.sessions.clear();
        self.set_wallet(None);

        info!("Stopping RPC server for network {}", self.settings.network);
        self.local_addr = None;
        self.started = false;
    }

    /// Registers a single JSON-RPC method handler (lookup key is lowercased).
    pub fn register_method(&mut self, handler: RpcHandler) {
        let key = handler.descriptor().name.to_ascii_lowercase();
        self.handler_lookup.write().insert(key, Arc::new(handler));
    }

    /// Registers a batch of JSON-RPC method handlers.
    pub fn register_handlers(&mut self, handlers: Vec<RpcHandler>) {
        for handler in handlers {
            self.register_method(handler);
        }
    }

    /// Returns `true` if the server listener is currently running.
    #[must_use]
    pub const fn is_started(&self) -> bool {
        self.started
    }

    /// Stops the server and clears all registered handlers, wallet references, and sessions.
    pub fn dispose(&mut self) {
        self.stop_rpc_server();
        self.handler_lookup.write().clear();
        self.set_wallet(None);
        self.sessions.clear();
    }

    /// Sets or clears the active wallet and invokes any registered change callback.
    pub fn set_wallet(&self, wallet: Option<Arc<dyn Wallet>>) {
        *self.wallet.write() = wallet;
        if let Some(callback) = &self.wallet_change_callback {
            callback(self.wallet.read().clone());
        }
    }

    /// Returns the currently attached wallet, if any.
    #[must_use]
    pub fn wallet(&self) -> Option<Arc<dyn Wallet>> {
        self.wallet.read().clone()
    }

    /// Registers a callback invoked whenever [`Self::set_wallet`] updates the wallet.
    pub fn set_wallet_change_callback(&mut self, callback: Option<WalletChangeCallback>) {
        self.wallet_change_callback = callback;
    }

    /// Records whether `DeferredRelayService` is active for discovery metadata.
    pub fn set_deferred_relay_enabled(&mut self, enabled: bool) {
        self.deferred_relay_enabled = enabled;
    }

    /// Installs trusted signer configuration for protected wallet RPC methods.
    ///
    /// A signer runtime cannot be installed unless the active RPC server has
    /// non-blank credentials, because otherwise no authenticated caller exists
    /// from which to derive a protected signing principal.
    pub fn set_signer_runtime(
        &mut self,
        runtime: Option<RpcSignerRuntime>,
    ) -> Result<(), &'static str> {
        if runtime.is_some()
            && (self.settings.rpc_user.trim().is_empty()
                || self.settings.rpc_pass.trim().is_empty())
        {
            self.signer_runtime = None;
            return Err("RPC signer runtime requires non-blank RPC credentials");
        }
        self.signer_runtime = runtime;
        Ok(())
    }

    /// Returns trusted signer configuration, if node startup installed it.
    #[must_use]
    pub fn signer_runtime(&self) -> Option<&RpcSignerRuntime> {
        self.signer_runtime.as_ref()
    }

    /// Installs the host-side encrypted transaction submitter used by the
    /// opt-in `sendrawtransactionencrypted` endpoint.
    ///
    /// Installed only when privacy mode is explicitly enabled in node
    /// configuration; while unset the endpoint is not registered.
    pub fn set_privacy_submitter(
        &mut self,
        submitter: Option<Arc<dyn EncryptedTransactionSubmitter>>,
    ) {
        self.privacy_submitter = submitter;
    }

    /// Returns the encrypted transaction submitter, if privacy mode startup
    /// installed one.
    #[must_use]
    pub fn privacy_submitter(&self) -> Option<Arc<dyn EncryptedTransactionSubmitter>> {
        self.privacy_submitter.clone()
    }

    /// Whether privacy-mode encrypted submission is active on this server.
    #[must_use]
    pub fn is_privacy_submission_enabled(&self) -> bool {
        self.privacy_submitter.is_some()
    }

    /// Installs the host-side oracle response submitter used by `submitoracleresponse`.
    pub fn set_oracle_submitter(&mut self, submitter: Option<Arc<dyn OracleResponseSubmitter>>) {
        self.oracle_submitter = submitter;
    }

    /// Returns the oracle response submitter, if an active `OracleService` installed one.
    #[must_use]
    pub fn oracle_submitter(&self) -> Option<Arc<dyn OracleResponseSubmitter>> {
        self.oracle_submitter.clone()
    }

    pub(crate) fn handlers_guard(&self) -> RwLockReadGuard<'_, HashMap<String, Arc<RpcHandler>>> {
        self.handler_lookup.read()
    }

    /// Dispatches a JSON-RPC call directly against the registered handlers
    /// without starting an HTTP listener, returning the standard JSON-RPC 2.0
    /// response object (`jsonrpc`, `id`, `result` or `error`).
    #[must_use]
    pub fn dispatch_jsonrpc_call(
        &self,
        id: Option<serde_json::Value>,
        method: &str,
        params: &[serde_json::Value],
    ) -> serde_json::Value {
        match self.dispatch_registered_call(method, params) {
            Ok(result) => super::routes::success_response(id, result),
            Err(err) => super::routes::error_response(id, err),
        }
    }

    /// Internal callers can consume the typed result without building and
    /// immediately unpacking a JSON-RPC envelope or duplicating error data.
    pub(crate) fn dispatch_registered_call(
        &self,
        method: &str,
        params: &[serde_json::Value],
    ) -> Result<serde_json::Value, RpcError> {
        let method_key = crate::rpc_helpers::rpc_method_key(method);
        if !self.settings.disabled_methods.is_empty()
            && self
                .settings
                .disabled_methods
                .iter()
                .any(|disabled| disabled.eq_ignore_ascii_case(&method_key))
        {
            return Err(RpcError::access_denied());
        }

        let handler = self.handler_lookup.read().get(method_key.as_ref()).cloned();
        let Some(handler) = handler else {
            return Err(RpcError::method_not_found().with_data(method.to_string()));
        };
        if handler.descriptor().requires_auth {
            return Err(RpcError::access_denied());
        }

        handler.callback()(self, params)
    }

    /// Whether a method with this exact name (case-insensitive) is currently
    /// registered. Used to assert opt-in endpoints stay absent by default.
    #[must_use]
    pub fn is_method_registered(&self, name: &str) -> bool {
        let key = name.to_ascii_lowercase();
        self.handler_lookup.read().contains_key(&key)
    }

    #[cfg(test)]
    pub(crate) fn active_session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Ensures the global RPC request/error counters are registered in the
    /// default Prometheus registry even before the first RPC request arrives.
    pub fn ensure_prometheus_metrics_registered() {
        let _ = std::sync::LazyLock::force(&RPC_REQ_TOTAL);
        let _ = std::sync::LazyLock::force(&RPC_ERR_TOTAL);
        let _ = std::sync::LazyLock::force(&RPC_CIDR_DENIED_TOTAL);
        let _ = std::sync::LazyLock::force(&RPC_AUTH_FAILED_TOTAL);
        let _ = std::sync::LazyLock::force(&RPC_DISABLED_METHOD_DENIED_TOTAL);
        let _ = std::sync::LazyLock::force(&RPC_TX_ACCEPTED_TOTAL);
        let _ = std::sync::LazyLock::force(&RPC_TX_REJECTED_TOTAL);
    }
}
