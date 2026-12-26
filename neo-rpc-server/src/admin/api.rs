//! HTTP surface: routes, handlers, and response formatting.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use crate::admin::auth::{AdminAuth, AuthDecision, AuthThrottled, ForbiddenSource};
use crate::admin::config_api::{self, ConfigChange};
use crate::admin::state::{
    AdminAction, AdminServerConfig, AdminSources, JsonSource, SNAPSHOT_STALE_AFTER_SECS, unix_now,
};
use serde_json::json;

mod handlers;
use handlers::*;

/// Hard cap for request bodies on the writing routes (config patches and
/// operator actions). Everything the console accepts is a small JSON
/// document; larger uploads are refused with 413 before the body is read.
const MAX_BODY_BYTES: u64 = 64 * 1024;

/// Resource limits of the console listener.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Longest a connection may take to send a request head. A slower one is
    /// closed before any route sees it, so an idle connection cannot hold its
    /// task and socket for longer than this.
    pub(crate) header_timeout: Duration,
    /// Most connections served at once. A connection that arrives while they are
    /// all taken is closed at once instead of parking on a task that holds a
    /// socket.
    pub(crate) max_connections: usize,
    /// How long open connections get to finish the request they are serving once
    /// shutdown is signalled.
    pub(crate) shutdown_grace: Duration,
}

impl Limits {
    /// What [`serve_admin`] runs with.
    pub(crate) const DEFAULT: Self = Self {
        header_timeout: Duration::from_secs(15),
        max_connections: 64,
        shutdown_grace: Duration::from_secs(10),
    };
}

/// Pause after a failed accept, so an error that persists (file descriptors
/// exhausted) is not spun on.
const ACCEPT_RETRY: Duration = Duration::from_millis(250);

const MAX_ADMIN_BODY_READ_DURATION: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_ADMIN_BODY_CHUNK_IDLE: std::time::Duration = std::time::Duration::from_secs(10);

/// Reads a request body up to [`MAX_BODY_BYTES`], checking `Content-Length`
/// first and enforcing the cap and idle/total deadlines while streaming.
async fn read_limited_body(req: Request) -> Result<bytes::Bytes, Box<Response>> {
    if let Some(declared) = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        && declared > MAX_BODY_BYTES
    {
        return Err(Box::new(body_limit_error()));
    }

    let mut stream = req.into_body().into_data_stream();
    let mut body = bytes::BytesMut::new();
    let deadline = tokio::time::Instant::now() + MAX_ADMIN_BODY_READ_DURATION;
    loop {
        let now = tokio::time::Instant::now();
        let Some(remaining_budget) = deadline.checked_duration_since(now) else {
            return Err(Box::new(json_error(
                StatusCode::REQUEST_TIMEOUT,
                "request body read timed out".to_string(),
            )));
        };
        let step_timeout = remaining_budget.min(MAX_ADMIN_BODY_CHUNK_IDLE);
        let next = tokio::time::timeout(step_timeout, futures::StreamExt::next(&mut stream))
            .await
            .map_err(|_| {
                Box::new(json_error(
                    StatusCode::REQUEST_TIMEOUT,
                    "request body read timed out".to_string(),
                ))
            })?;
        let Some(chunk) = next else {
            break;
        };
        let bytes = chunk.map_err(|_| {
            Box::new(json_error(
                StatusCode::BAD_REQUEST,
                "failed to read request body".to_string(),
            ))
        })?;
        let new_len = body
            .len()
            .checked_add(bytes.len())
            .ok_or_else(|| Box::new(body_limit_error()))?;
        if new_len as u64 > MAX_BODY_BYTES {
            return Err(Box::new(body_limit_error()));
        }
        body.extend_from_slice(&bytes);
    }
    Ok(body.freeze())
}

/// Builds one POST operator-action handler closure backed by `action`
/// (503 when the embedder does not provide that action).
fn action_router(action: Option<AdminAction>) -> axum::routing::MethodRouter {
    routing::post(move |req: Request| {
        let action = action.clone();
        async move {
            match read_limited_body(req).await {
                Ok(body) => dispatch_action(action, body).await,
                Err(response) => *response,
            }
        }
    })
}

/// The 413 response for a body over [`MAX_BODY_BYTES`], whether declared in
/// the content-length header or buffered past the cap.
fn body_limit_error() -> Response {
    json_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("request body exceeds the {MAX_BODY_BYTES} byte console limit"),
    )
}

/// Shared server state.
pub(crate) struct AdminState {
    pub(crate) auth: Arc<AdminAuth>,
    pub(crate) sources: AdminSources,
}

impl AdminState {
    /// Builds state from a token without starting the server (tests only).
    #[cfg(test)]
    pub(crate) fn new_for_testing(token: &str, sources: AdminSources) -> Self {
        Self {
            auth: Arc::new(AdminAuth::new(token)),
            sources,
        }
    }
}

/// The embedded single-file console.
pub(crate) const INDEX_HTML: &str = include_str!("ui/index.html");

/// Content-Security-Policy for the single-file UI.
///
/// The UI is one document with inline styles/scripts and same-origin
/// `fetch` calls; nothing else is allowed to load or execute.
pub(crate) const UI_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; \
     script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; \
     base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Serves the console until `shutdown` resolves.
///
/// When the configuration carries no token, an ephemeral token is generated
/// and logged once (bind is required to be loopback in that case).
///
/// # Errors
///
/// Returns [`crate::admin::AdminError::InsecureConfiguration`] when the
/// configuration violates the fail-closed policy.
pub async fn serve_admin<F>(
    config: AdminServerConfig,
    sources: AdminSources,
    shutdown: F,
) -> Result<(), crate::admin::AdminError>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    crate::admin::state::validate_admin_config(&config)?;

    let token = match config.token.as_deref() {
        Some(token) => token.clone(),
        None => {
            let token = ephemeral_token();
            // Never log plaintext bearer tokens into tracing/log files (which are
            // served via GET /api/logs). Emit once directly to stderr for the
            // interactive operator and log only a non-secret notice.
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                format!(
                    "neo-admin: generated ephemeral loopback token (valid for this boot only): {token}\n"
                )
                .as_bytes(),
            );
            tracing::info!(
                target: "neo::admin",
                "admin console: generated ephemeral loopback token (written to stderr; not persisted to logs)"
            );
            token
        }
    };

    let mut auth = AdminAuth::new(&token);
    if let Some(proxy) = config.trusted_proxy {
        auth = auth.with_trusted_proxy(proxy);
        tracing::info!(
            target: "neo::admin",
            %proxy,
            "admin console: accepting requests only from the trusted proxy"
        );
    }
    let state = Arc::new(AdminState {
        auth: Arc::new(auth),
        sources,
    });

    tracing::info!(
        target: "neo::admin",
        bind = %config.bind,
        port = config.port,
        "admin console started"
    );
    if !config.bind.is_loopback() {
        tracing::warn!(
            target: "neo::admin",
            "admin console bound to a non-loopback address; restrict it with a firewall"
        );
    }

    // Bound before the server starts, so an address in use is an error rather
    // than a panic on a detached task.
    let listener = tokio::net::TcpListener::bind((config.bind, config.port)).await?;
    serve_http1(listener, routes(state), shutdown, Limits::DEFAULT).await;
    Ok(())
}

/// Serves `routes` on HTTP/1 connections until `shutdown` resolves, then on
/// each connection still open until the request it is serving is answered.
///
/// HTTP/2 is not compiled in: a client that sends its preface is refused by
/// the HTTP/1 parser. The TCP peer of every connection is inserted into the
/// request as a `SocketAddr` extension, which is where [`require_auth`] takes
/// the client from.
pub(crate) async fn serve_http1<F>(
    listener: tokio::net::TcpListener,
    routes: Router,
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
        while open.try_join_next().is_some() {}
        let (stream, remote) = tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = open.join_next(), if !open.is_empty() => continue,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    tracing::warn!(target: "neo::admin", %error, "admin console accept failed");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                }
            },
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            tracing::warn!(
                target: "neo::admin",
                "admin console is serving {} connections; closing a new one",
                limits.max_connections
            );
            continue;
        };
        let connection_routes = routes.clone();
        let mut closed = closed.clone();
        open.spawn(async move {
            let _slot = slot;
            let service = service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
                let svc = TowerToHyperService::new(connection_routes.clone());
                async move {
                    // The routes take the client from this extension: the TCP
                    // peer, never an address named by a header the client wrote.
                    request.extensions_mut().insert(remote);
                    hyper::service::Service::call(&svc, request).await
                }
            });
            let mut http = http1::Builder::new();
            // hyper checks the deadline with this timer, and refuses to
            // serve a connection at all when the deadline has none.
            http.timer(TokioTimer::new());
            http.header_read_timeout(limits.header_timeout);
            let mut connection = http.serve_connection(TokioIo::new(stream), service);
            tokio::select! {
                result = &mut connection => {
                    if let Err(error) = result {
                        tracing::debug!(target: "neo::admin", %remote, %error, "admin connection closed with an error");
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

fn ephemeral_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Builds the full route tree (public UI + protected API), including security
/// headers and JSON fallbacks so tests and production share the same surface.
pub(crate) fn routes(state: Arc<AdminState>) -> Router {
    let api = api_routes(state);

    Router::new()
        .route("/", routing::get(ui_index))
        .route(
            "/healthz",
            routing::get(|| async { json_ok(json!({"ok": true})) }),
        )
        .route(
            "/livez",
            routing::get(|| async { json_ok(json!({"live": true})) }),
        )
        .route(
            "/readyz",
            routing::get(|| async { json_ok(json!({"ready": true})) }),
        )
        .merge(api)
        .fallback(|| async { json_error(StatusCode::NOT_FOUND, "not found".to_string()) })
        .method_not_allowed_fallback(|| async {
            json_error(
                StatusCode::METHOD_NOT_ALLOWED,
                "method not allowed".to_string(),
            )
        })
        // Security headers apply to every response, including errors and
        // fallbacks. `no-store` keeps node data out of any intermediary cache.
        .layer(middleware::from_fn(admin_request_id_middleware))
        .layer(middleware::map_response(security_headers))
}

async fn admin_request_id_middleware(req: Request, next: Next) -> Response {
    static NEXT_ADMIN_REQ_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let req_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .map_or_else(
            || {
                format!(
                    "adm-{:016x}",
                    NEXT_ADMIN_REQ_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                )
            },
            str::to_owned,
        );
    let span = tracing::debug_span!(target: "neo::admin", "admin_http", request_id = %req_id, method = %req.method(), path = %req.uri().path());
    let _enter = span.enter();
    let mut resp = next.run(req).await;
    if let Ok(value) = HeaderValue::from_str(&req_id) {
        resp.headers_mut().insert("x-request-id", value);
    }
    resp
}

async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    response
}

async fn ui_index() -> Response {
    let mut response = Html(INDEX_HTML).into_response();
    response
        .headers_mut()
        .insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(UI_CSP));
    response
}

fn api_routes(state: Arc<AdminState>) -> Router {
    let auth = Arc::clone(&state.auth);
    let actions = state.sources.actions.clone();
    let s = |state: &Arc<AdminState>| Arc::clone(state);

    Router::new()
        .route(
            "/api/overview",
            routing::get({
                let st = s(&state);
                move || get_overview(Arc::clone(&st))
            }),
        )
        .route(
            "/api/config",
            routing::any({
                let st = s(&state);
                move |req: Request| config_handler(Arc::clone(&st), req)
            }),
        )
        .route(
            "/api/keys",
            routing::get({
                let st = s(&state);
                move || get_keys(Arc::clone(&st))
            }),
        )
        .route(
            "/api/signers",
            routing::get({
                let st = s(&state);
                move || get_signers(Arc::clone(&st))
            }),
        )
        .route(
            "/api/tee",
            routing::get({
                let st = s(&state);
                move || get_tee(Arc::clone(&st))
            }),
        )
        .route(
            "/api/peers",
            routing::get({
                let st = s(&state);
                move || get_peers(Arc::clone(&st))
            }),
        )
        .route(
            "/api/logs",
            routing::get({
                let st = s(&state);
                move || get_logs(Arc::clone(&st))
            }),
        )
        .route(
            "/api/metrics",
            routing::get({
                let st = s(&state);
                move || get_metrics(Arc::clone(&st))
            }),
        )
        .route(
            "/api/roles",
            routing::get({
                let st = s(&state);
                move || get_roles(Arc::clone(&st))
            }),
        )
        .route(
            "/api/monitoring",
            routing::get({
                let st = s(&state);
                move || get_monitoring(Arc::clone(&st))
            }),
        )
        .route(
            "/api/ai-agent",
            routing::get({
                let st = s(&state);
                move || get_ai_agent(Arc::clone(&st))
            }),
        )
        .route(
            "/api/backup",
            routing::get({
                let st = s(&state);
                move || get_backup(Arc::clone(&st))
            }),
        )
        .route(
            "/api/storage",
            routing::get({
                let st = s(&state);
                move || get_storage(Arc::clone(&st))
            }),
        )
        .route(
            "/api/security/scorecard",
            routing::get({
                let st = s(&state);
                move || get_security_scorecard(Arc::clone(&st))
            }),
        )
        // Operator actions: POST endpoints whose side effects live in the embedder.
        .route("/api/wallet/create", action_router(actions.create_wallet))
        .route("/api/wallet/open", action_router(actions.open_wallet))
        .route(
            "/api/wallet/attach",
            action_router(actions.attach_node_wallet),
        )
        .route(
            "/api/security/rotate-rpc-credentials",
            action_router(actions.rotate_rpc_credentials),
        )
        .route(
            "/api/signers/configure",
            action_router(actions.configure_signer_service),
        )
        .route(
            "/api/roles/configure",
            action_router(actions.configure_role),
        )
        .route(
            "/api/telemetry/configure",
            action_router(actions.configure_telemetry),
        )
        .route(
            "/api/ai-agent/diagnose",
            action_router(actions.diagnose_ai_agent),
        )
        .route("/api/backup/start", action_router(actions.start_backup))
        .route(
            "/api/storage/measure",
            action_router(actions.measure_storage),
        )
        .route("/api/peers/setban", action_router(actions.set_peer_ban))
        .route_layer(middleware::from_fn(move |req: Request, next: Next| {
            let auth = Arc::clone(&auth);
            require_auth(auth, req, next)
        }))
}

async fn config_handler(state: Arc<AdminState>, req: Request) -> Response {
    let method = req.method().clone();
    let body = match read_limited_body(req).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    if body.len() > MAX_BODY_BYTES as usize {
        return body_limit_error();
    }
    if method == Method::GET {
        return get_config(state).await;
    }
    if method == Method::PUT {
        let request: ConfigPatchRequest = match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(error) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid request body: {error}"),
                );
            }
        };
        return put_config(state, request).await;
    }
    json_error(
        StatusCode::METHOD_NOT_ALLOWED,
        "use GET to view or PUT to change the profile".to_string(),
    )
}

#[derive(serde::Deserialize)]
struct ConfigPatchRequest {
    changes: Vec<ConfigChange>,
}

fn check_authorization(
    auth: &AdminAuth,
    headers: &HeaderMap,
    remote: Option<SocketAddr>,
) -> Result<(), Box<Response>> {
    // Coalesce ALL X-Forwarded-For header lines in wire order so an attacker
    // cannot prepend a separate header line to spoof an arbitrary hop.
    // Enforce `trusted_proxy` source validation BEFORE checking Authorization so
    // direct requests bypassing the configured proxy always receive 403 Forbidden.
    let forwarded_joined = {
        let mut parts = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok());
        let first = parts.next();
        first.map(|f| {
            let mut out = f.to_string();
            for p in parts {
                out.push(',');
                out.push_str(p);
            }
            out
        })
    };
    let source = match auth.client_source(remote, forwarded_joined.as_deref()) {
        Ok(source) => source,
        Err(ForbiddenSource) => {
            return Err(Box::new(json_error(
                StatusCode::FORBIDDEN,
                "admin console accepts requests only through its configured trusted proxy"
                    .to_string(),
            )));
        }
    };
    let Some(header) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return Err(Box::new(json_error(
            StatusCode::UNAUTHORIZED,
            "missing or invalid admin token".to_string(),
        )));
    };
    // Route non-`Bearer ` Authorization headers through `auth.authorize` as a
    // failed attempt so malformed headers are logged and rate-limited too.
    let decision = match header.strip_prefix("Bearer ") {
        Some(token) => auth.authorize(token, source),
        None => auth.authorize("", source),
    };
    match decision {
        AuthDecision::Authorized => Ok(()),
        AuthDecision::Rejected => Err(Box::new(json_error(
            StatusCode::UNAUTHORIZED,
            "missing or invalid admin token".to_string(),
        ))),
        AuthDecision::Throttled(retry_after_ms) => {
            let retry_after_secs = u64::div_ceil(AuthThrottled(retry_after_ms).0, 1000);
            let mut resp = json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed attempts; retry later".to_string(),
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert("retry-after", val);
            }
            Err(Box::new(resp))
        }
    }
}

async fn require_auth(auth: Arc<AdminAuth>, req: Request, next: Next) -> Response {
    let remote = req.extensions().get::<SocketAddr>().copied();
    if let Err(response) = check_authorization(&auth, req.headers(), remote) {
        return *response;
    }
    next.run(req).await
}

/// Convenience constructor used by this crate's and the embedder's tests.
#[cfg(test)]
pub(crate) fn snapshot_store_for_testing() -> crate::admin::state::NodeSnapshotStore {
    crate::admin::state::NodeSnapshotStore::new(test_snapshot())
}

#[cfg(test)]
fn test_snapshot() -> crate::admin::state::NodeSnapshot {
    use crate::admin::state::NodeSnapshot;
    NodeSnapshot {
        version: env!("CARGO_PKG_VERSION").to_string(),
        network_name: "privatenet".to_string(),
        network_magic: "0x4e454f50".to_string(),
        started_at_unix: 0,
        updated_at_unix: 0,
        block_height: 0,
        header_height: 0,
        header_lag: 0,
        peer_lag: 0,
        peer_count: 0,
        mempool_verified: 0,
        mempool_unverified: 0,
        mempool_total: 0,
        is_syncing: false,
        fast_sync: false,
        execution_mode: "canonical".to_string(),
        storage_path: None,
        storage_backend: "memory".to_string(),
        storage_read_only: false,
        rpc_enabled: false,
        consensus_enabled: false,
        oracle_enabled: false,
        state_service_enabled: false,
        state_local_root_index: None,
        state_validated_root_index: None,
        state_lag: None,
        deferred_relay_count: None,
        privacy_enabled: false,
        tee_enabled: false,
        disk_free_gb: None,
        disk_total_gb: None,
    }
}
