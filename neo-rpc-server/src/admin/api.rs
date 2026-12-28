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

use crate::admin::auth::{AdminAuth, AuthDecision, ForbiddenSource};
use crate::admin::config_api::{self, ConfigChange};
use crate::admin::state::{
    AdminAction, AdminServerConfig, AdminSources, JsonSource, SNAPSHOT_STALE_AFTER_SECS, unix_now,
};
use serde_json::json;

#[cfg(feature = "mcp")]
mod agent;
#[cfg(feature = "mcp")]
pub use agent::{AgentAccess, AgentDenied, AgentScope};
#[cfg(feature = "mcp")]
pub use mempool::AgentPool;
mod advisory;
mod handlers;
mod mempool;
mod session;
mod signing;
use handlers::*;

/// Cap for JSON bodies. Reject oversized declarations immediately and
/// enforce the same limit on streamed chunks.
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
    fn is_council(&self) -> bool {
        self.sources.snapshot.role.as_deref() == Some("council")
    }

    /// Builds state from a token without starting the server (tests only).
    #[cfg(test)]
    pub(crate) fn new_for_testing(token: &str, sources: AdminSources) -> Self {
        Self {
            auth: Arc::new(AdminAuth::new(token)),
            sources,
        }
    }
}

/// The UI document and its static assets are compiled into the binary.
pub(crate) const INDEX_HTML: &str = include_str!("ui/index.html");
pub(crate) const UI_FILES: &[(&str, &str)] = &[
    ("/ui/admin.css", include_str!("ui/admin.css")),
    ("/ui/app.js", include_str!("ui/app.js")),
    ("/ui/base.js", include_str!("ui/base.js")),
    ("/ui/overview.js", include_str!("ui/overview.js")),
    ("/ui/pool.js", include_str!("ui/pool.js")),
    ("/ui/outcome.js", include_str!("ui/outcome.js")),
    ("/ui/network.js", include_str!("ui/network.js")),
    ("/ui/consensus.js", include_str!("ui/consensus.js")),
    ("/ui/storage.js", include_str!("ui/storage.js")),
    ("/ui/access.js", include_str!("ui/access.js")),
    ("/ui/config.js", include_str!("ui/config.js")),
    ("/ui/integrations.js", include_str!("ui/integrations.js")),
    ("/ui/council.js", include_str!("ui/council.js")),
    (
        "/ui/council-status.js",
        include_str!("ui/council-status.js"),
    ),
    ("/ui/governance.js", include_str!("ui/governance.js")),
    ("/ui/keys.js", include_str!("ui/keys.js")),
    ("/ui/ops.js", include_str!("ui/ops.js")),
    ("/ui/assistant.js", include_str!("ui/assistant.js")),
];
pub(crate) const UI_CSP: &str = "default-src 'none'; style-src 'self'; \
     script-src 'self'; connect-src 'self'; img-src 'self' data:; \
     base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Serves the console until `shutdown` resolves.
///
/// When the configuration carries no token, an ephemeral token is generated
/// and delivered on the terminal or via a temporary file on loopback.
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
    bind_admin(config, sources, Default::default(), shutdown)
        .await?
        .await;
    Ok(())
}

/// Bind before the node reports readiness and return the serving task.
///
/// # Errors
/// Rejects invalid server or access configuration before binding the listener.
pub async fn bind_admin<F>(
    config: AdminServerConfig,
    sources: AdminSources,
    options: super::AdminAccessOptions,
    shutdown: F,
) -> Result<impl Future<Output = ()> + Send + 'static, crate::admin::AdminError>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    Ok(AdminListener::bind(config, options)
        .await?
        .serve(sources, shutdown))
}

/// Bind an isolated devnet console. This surface has the same browser login
/// and access settings as a node, with only the two network operations.
///
/// # Errors
/// Rejects invalid access options or a port already in use.
pub async fn bind_devnet<F>(
    config: AdminServerConfig,
    status: JsonSource,
    control: AdminAction,
    mut options: super::AdminAccessOptions,
    shutdown: F,
) -> Result<impl Future<Output = ()> + Send + 'static, crate::admin::AdminError>
where
    F: Future<Output = ()> + Send + 'static,
{
    options.manual_signing = false;
    let listener = AdminListener::bind(config, options).await?;
    Ok(listener.serve_devnet(status, control, shutdown))
}

/// An authenticated listener reserved before the node activates its signing
/// services. It accepts no HTTP requests until the serving task is polled.
pub struct AdminListener {
    listener: tokio::net::TcpListener,
    auth: Arc<AdminAuth>,
    credential_file: Option<tempfile::NamedTempFile>,
}

impl std::fmt::Debug for AdminListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminListener")
            .field("address", &self.listener.local_addr())
            .finish_non_exhaustive()
    }
}

impl AdminListener {
    /// Validate access controls and reserve the configured socket atomically.
    ///
    /// # Errors
    /// Returns an error for invalid policy, credential delivery or bind failure.
    pub async fn bind(
        config: AdminServerConfig,
        options: super::AdminAccessOptions,
    ) -> Result<Self, crate::admin::AdminError> {
        let access = options.open_for(&config)?;
        let listener = tokio::net::TcpListener::bind((config.bind, config.port)).await?;

        let mut credential_file = None;
        let mut auth = if let Some(token) = config.token.as_deref() {
            AdminAuth::new(token)
        } else {
            let token = ephemeral_token();
            credential_file = deliver_token(&token).map_err(super::AdminError::Credential)?;
            AdminAuth::new(&token)
        };
        auth.access = access;
        if let Some(proxy) = config.trusted_proxy {
            auth = auth.with_trusted_proxy(proxy);
            tracing::info!(
                target: "neo::admin",
                %proxy,
                "admin console: accepting requests only from the trusted proxy"
            );
        }
        tracing::info!(
            target: "neo::admin",
            bind = %config.bind,
            port = config.port,
            "admin console socket reserved"
        );
        if !config.bind.is_loopback() {
            tracing::warn!(
                target: "neo::admin",
                "admin console bound to a non-loopback address; restrict it with a firewall"
            );
        }

        Ok(Self {
            listener,
            auth: Arc::new(auth),
            credential_file,
        })
    }

    /// Show authenticated progress while the ledger is unavailable. The caller
    /// retains the reservation, access policy, login sessions and token file for
    /// the fully initialized console. No operational routes are attached here.
    pub async fn serve_bootstrap(
        &self,
        status: JsonSource,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) {
        let app = bootstrap_routes(self.auth.clone(), status);
        serve_http1(&self.listener, app, shutdown, Limits::DEFAULT).await;
    }

    /// Start a console for a fully initialized node using this reservation.
    pub fn serve(
        self,
        sources: AdminSources,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> impl Future<Output = ()> + Send + 'static {
        self.serve_with_integrations(sources, None, shutdown)
    }

    /// Serve a node with an optional read-only system integration report.
    /// The callback runs on a blocking worker after authentication. Supply
    /// only public service facts and upgrade summaries, never raw settings,
    /// command lines, file paths or credentials.
    pub fn serve_with_integrations(
        self,
        sources: AdminSources,
        integrations: Option<JsonSource>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> impl Future<Output = ()> + Send + 'static {
        self.serve_with(shutdown, move |auth| {
            node_routes(Arc::new(AdminState { auth, sources }), integrations)
        })
    }

    /// Serve only private-network status and control on this reservation.
    /// A colocated Agent can share the live access policy before serving.
    pub fn serve_devnet(
        self,
        status: JsonSource,
        control: AdminAction,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> impl Future<Output = ()> + Send + 'static {
        self.serve_with(shutdown, move |auth| network_routes(auth, status, control))
    }

    /// Share the login and policy controls with a NeoFS process. This surface
    /// has no wallet, N3 RPC, profile mutation or devnet actions.
    pub fn serve_neofs(
        self,
        status: JsonSource,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> impl Future<Output = ()> + Send + 'static {
        self.serve_with(shutdown, move |auth| storage_routes(auth, status))
    }

    fn serve_with(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
        build: impl FnOnce(Arc<AdminAuth>) -> Router,
    ) -> impl Future<Output = ()> + Send + 'static {
        let app = build(self.auth);
        async move {
            let _credential_file = self.credential_file;
            serve_http1(self.listener, app, shutdown, Limits::DEFAULT).await;
        }
    }
}

/// Serves `routes` on HTTP/1 connections until `shutdown` resolves, then on
/// each connection still open until the request it is serving is answered.
///
/// The HTTP/1 parser rejects an HTTP/2 preface. Each request carries the
/// TCP peer as a `SocketAddr` extension for `session::require_auth`.
pub(crate) async fn serve_http1<F>(
    listener: impl std::borrow::Borrow<tokio::net::TcpListener>,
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
            accepted = listener.borrow().accept() => match accepted {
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

fn ephemeral_token() -> zeroize::Zeroizing<String> {
    use rand::RngCore;
    let mut bytes = zeroize::Zeroizing::new([0u8; 24]);
    rand::rngs::OsRng.fill_bytes(bytes.as_mut());
    zeroize::Zeroizing::new(hex::encode(bytes.as_slice()))
}

// Supervisors, redirected output and CI routinely collect stderr. In that
// case print only a path, with a file lifetime tied to the serving future.
fn deliver_token(token: &str) -> std::io::Result<Option<tempfile::NamedTempFile>> {
    use std::io::{IsTerminal, Write};
    let mut output = std::io::stderr().lock();
    if output.is_terminal() {
        writeln!(
            output,
            "neo-admin: loopback token for this boot only: {token}"
        )?;
        return Ok(None);
    }
    let mut file = tempfile::Builder::new()
        .prefix("neo-admin-")
        .suffix(".token")
        .tempfile()?;
    file.write_all(token.as_bytes())?;
    file.flush()?;
    writeln!(
        output,
        "neo-admin: temporary loopback token file: {}",
        file.path().display()
    )?;
    Ok(Some(file))
}

#[cfg(test)]
pub(crate) fn routes(state: Arc<AdminState>) -> Router {
    node_routes(state, None)
}

/// Builds the full route tree (public UI + protected API), including security
/// headers and JSON fallbacks so tests and production share the same surface.
pub(crate) fn node_routes(state: Arc<AdminState>, integrations: Option<JsonSource>) -> Router {
    let snapshot = state.sources.snapshot.clone();
    let ready = routing::get(move || async move {
        let sampled = snapshot.read().await.updated_at_unix;
        let ready = !handlers::snapshot_is_stale(sampled, unix_now());
        ready_response(ready)
    });
    console_pages(api_routes(state, integrations), ready, Console::Node)
}

fn ready_response(ready: bool) -> Response {
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, axum::Json(json!({"ready":ready}))).into_response()
}

pub(crate) fn bootstrap_routes(auth: Arc<AdminAuth>, status: JsonSource) -> Router {
    let api = session::login_routes(auth.clone()).route(
        "/api/overview",
        routing::get(move || async move { json_ok(fresh_status(status())) }),
    );
    console_pages(
        authenticate(api, auth),
        routing::get(|| async { ready_response(false) }),
        Console::Node,
    )
}

pub(crate) fn network_routes(
    auth: Arc<AdminAuth>,
    status: JsonSource,
    control: AdminAction,
) -> Router {
    let read = Arc::clone(&status);
    let control: AdminAction = Arc::new(move |body| control(body).map(fresh_status));
    let endpoints = Router::new()
        .route(
            "/api/network",
            routing::get(move || async move { json_ok(fresh_status(read())) }),
        )
        .route("/api/network/control", action_router(Some(control)));
    console_pages(
        protected(endpoints, auth),
        status_ready(status),
        Console::Devnet,
    )
}

pub(crate) fn storage_routes(auth: Arc<AdminAuth>, status: JsonSource) -> Router {
    let read = Arc::clone(&status);
    let endpoints = Router::new().route(
        "/api/neofs",
        routing::get(move || async move { json_ok(fresh_status(read())) }),
    );
    console_pages(
        protected(endpoints, auth),
        status_ready(status),
        Console::NeoFs,
    )
}

/// Apply the same sample lifetime as `/readyz` to a devnet or storage report.
/// Web and Agent clients need not share the supervisor's wall clock.
#[must_use]
pub fn fresh_status(mut data: serde_json::Value) -> serde_json::Value {
    let now = unix_now();
    let sampled = data["updated_at_unix"].as_u64().unwrap_or_default();
    let remaining = if data["stale"] == true {
        0
    } else {
        handlers::snapshot_fresh_for_secs(sampled, now)
    };
    let Some(object) = data.as_object_mut() else {
        return json!({"ready":false, "stale":true, "fresh_for_secs":0});
    };
    if remaining == 0 {
        object.insert("ready".into(), json!(false));
    }
    object.insert("stale".into(), json!(remaining == 0));
    object.insert("fresh_for_secs".into(), json!(remaining));
    data
}

fn status_ready(status: JsonSource) -> routing::MethodRouter {
    routing::get(move || async move { ready_response(fresh_status(status())["ready"] == true) })
}

#[derive(Clone, Copy)]
enum Console {
    Node,
    Devnet,
    NeoFs,
}

fn console_pages(api: Router, ready: routing::MethodRouter, console: Console) -> Router {
    let mut pages = Router::new();
    for &(path, contents) in UI_FILES {
        let mime = if path.ends_with(".css") {
            "text/css; charset=utf-8"
        } else {
            "text/javascript; charset=utf-8"
        };
        pages = pages.route(
            path,
            routing::get(move || async move { ([("content-type", mime)], contents) }),
        );
    }
    pages
        .route("/", routing::get(move || async move { ui_index(console) }))
        .route(
            "/healthz",
            routing::get(|| async { json_ok(json!({"ok": true})) }),
        )
        .route(
            "/livez",
            routing::get(|| async { json_ok(json!({"live": true})) }),
        )
        .route("/readyz", ready)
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
    use tracing::Instrument as _;
    let span = tracing::debug_span!(target: "neo::admin", "admin_http", request_id = %req_id, method = %req.method(), path = %req.uri().path());
    let mut resp = next.run(req).instrument(span).await;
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
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    response
}

fn ui_index(console: Console) -> Response {
    let mut response = match console {
        Console::Node => Html(INDEX_HTML).into_response(),
        Console::Devnet => {
            Html(INDEX_HTML.replacen("<html ", "<html data-devnet ", 1)).into_response()
        }
        Console::NeoFs => {
            Html(INDEX_HTML.replacen("<html ", "<html data-neofs ", 1)).into_response()
        }
    };
    response
        .headers_mut()
        .insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(UI_CSP));
    response
}

fn api_routes(state: Arc<AdminState>, integrations: Option<JsonSource>) -> Router {
    let auth = Arc::clone(&state.auth);
    let actions = state.sources.actions.clone();
    let s = |state: &Arc<AdminState>| Arc::clone(state);

    let api = Router::new()
        .route(
            "/api/overview",
            routing::get({
                let st = s(&state);
                move || get_overview(Arc::clone(&st))
            }),
        )
        .route(
            "/api/history",
            routing::get({
                let st = s(&state);
                move |axum::extract::Query(range): axum::extract::Query<TimeRange>| async move {
                    history(&st, range)
                }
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
            "/api/config/preview",
            routing::post({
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
            "/api/integrations",
            routing::get(move || get_integrations(integrations.clone())),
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
        .merge(mempool::routes(Arc::clone(&auth), actions.mempool))
        .merge(signing::routes(state));
    protected(api, auth)
}

fn protected(api: Router, auth: Arc<AdminAuth>) -> Router {
    authenticate(api.merge(session::routes(auth.clone())), auth)
}

fn authenticate(api: Router, auth: Arc<AdminAuth>) -> Router {
    api.route_layer(middleware::from_fn(move |req: Request, next: Next| {
        let auth = Arc::clone(&auth);
        session::require_auth(auth, req, next)
    }))
}

async fn config_handler(state: Arc<AdminState>, req: Request) -> Response {
    let method = req.method().clone();
    let preview = method == Method::POST && req.uri().path() == "/api/config/preview";
    let browser = req
        .extensions()
        .get::<super::access::Grant>()
        .is_some_and(super::access::Grant::is_browser);
    if state.sources.config.path.as_os_str().is_empty() {
        return if method == Method::GET {
            json_ok(json!({"configured":false,"tree":{},"raw_masked":""}))
        } else {
            json_error(
                StatusCode::CONFLICT,
                "start with --config to enable profile edits".to_string(),
            )
        };
    }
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
    if method == Method::PUT || preview {
        let request: ConfigPatchRequest = match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(error) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid request body: {error}"),
                );
            }
        };
        if browser && request.revision.is_none() {
            return json_error(
                StatusCode::PRECONDITION_REQUIRED,
                "reload the profile before editing".to_owned(),
            );
        }
        return put_config(state, request, preview).await;
    }
    json_error(
        StatusCode::METHOD_NOT_ALLOWED,
        "use GET to view or PUT to change the profile".to_string(),
    )
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigPatchRequest {
    changes: Vec<ConfigChange>,
    revision: Option<String>,
}

fn client_source(
    auth: &AdminAuth,
    headers: &HeaderMap,
    remote: Option<SocketAddr>,
) -> Result<Option<std::net::IpAddr>, Box<Response>> {
    // Enforce `trusted_proxy` source validation BEFORE checking Authorization so
    // direct requests bypassing the configured proxy always receive 403 Forbidden.
    // Only the rightmost component of the last header can have been
    // appended by the configured proxy. An unreadable final header must
    // not cause a fallback to an earlier, client-supplied one.
    let forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok());
    let source = match auth.client_source(remote, forwarded) {
        Ok(source) => source,
        Err(ForbiddenSource) => {
            return Err(Box::new(json_error(
                StatusCode::FORBIDDEN,
                "admin console accepts requests only through its configured trusted proxy"
                    .to_string(),
            )));
        }
    };
    Ok(source)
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
