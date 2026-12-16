//! HTTP surface: routes, handlers, and rejection rendering.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tower_service::Service;

use crate::auth::{AdminAuth, AuthDecision, AuthThrottled, ForbiddenSource, Unauthorized};
use crate::config_api::{self, ConfigChange};
use crate::state::{
    AdminAction, AdminServerConfig, AdminSources, JsonSource, SNAPSHOT_STALE_AFTER_SECS, unix_now,
};
use serde_json::json;
use warp::Filter;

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

/// Rejection raised by [`body_limit`] and the handler-side size re-checks;
/// rendered as HTTP 413 by [`handle_rejection`].
#[derive(Debug)]
struct BodyTooLarge;

impl warp::reject::Reject for BodyTooLarge {}

/// Rejects requests that *declare* a body larger than [`MAX_BODY_BYTES`].
///
/// Unlike [`warp::body::content_length_limit`], this filter passes requests
/// without a `content-length` header (GETs and some test clients omit it);
/// the handlers re-check the buffered size so chunked bodies are bounded too.
fn body_limit() -> impl Filter<Extract = (), Error = warp::Rejection> + Clone {
    warp::header::optional::<u64>("content-length")
        .and_then(|declared: Option<u64>| async move {
            match declared {
                Some(length) if length > MAX_BODY_BYTES => Err(warp::reject::custom(BodyTooLarge)),
                _ => Ok(()),
            }
        })
        .untuple_one()
}

const MAX_ADMIN_BODY_READ_DURATION: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_ADMIN_BODY_CHUNK_IDLE: std::time::Duration = std::time::Duration::from_secs(10);

/// Reads a streamed request body up to [`MAX_BODY_BYTES`], rejecting chunked
/// or un-sized uploads before buffering past the cap or stalling.
async fn read_limited_body<S, B>(stream: S) -> Result<bytes::Bytes, warp::Rejection>
where
    S: futures::Stream<Item = Result<B, warp::Error>>,
    B: warp::Buf,
{
    tokio::pin!(stream);
    let mut body = bytes::BytesMut::new();
    let deadline = tokio::time::Instant::now() + MAX_ADMIN_BODY_READ_DURATION;
    loop {
        let now = tokio::time::Instant::now();
        let Some(remaining_budget) = deadline.checked_duration_since(now) else {
            return Err(warp::reject());
        };
        let step_timeout = remaining_budget.min(MAX_ADMIN_BODY_CHUNK_IDLE);
        let next = tokio::time::timeout(step_timeout, futures::StreamExt::next(&mut stream))
            .await
            .map_err(|_| warp::reject())?;
        let Some(chunk) = next else {
            break;
        };
        let mut buf = chunk.map_err(|_| warp::reject())?;
        let remaining = buf.remaining();
        let new_len = body
            .len()
            .checked_add(remaining)
            .ok_or_else(|| warp::reject::custom(BodyTooLarge))?;
        if new_len as u64 > MAX_BODY_BYTES {
            return Err(warp::reject::custom(BodyTooLarge));
        }
        while buf.has_remaining() {
            let chunk_slice = buf.chunk();
            body.extend_from_slice(chunk_slice);
            let len = chunk_slice.len();
            buf.advance(len);
        }
    }
    Ok(body.freeze())
}

/// Extracts a request body up to [`MAX_BODY_BYTES`], enforcing the limit both
/// from `Content-Length` and incrementally while streaming chunks.
fn limited_body() -> impl Filter<Extract = (bytes::Bytes,), Error = warp::Rejection> + Clone {
    body_limit()
        .and(warp::body::stream())
        .and_then(read_limited_body)
}

/// Builds one `/api/<segments...>` POST operator-action route: authenticated,
/// body-capped, and dispatched to the action the embedder registered for it
/// (503 when the embedder does not provide that action).
fn action_route(
    segments: &[&'static str],
    auth: impl Filter<Extract = (), Error = warp::Rejection> + Clone + Send + Sync + 'static,
    action: Option<AdminAction>,
) -> impl Filter<Extract = impl warp::Reply, Error = warp::Rejection> + Clone {
    let mut path = warp::path("api").boxed();
    for segment in segments {
        path = path.and(warp::path(*segment)).boxed();
    }
    path.and(warp::post())
        .and(auth)
        .and(limited_body())
        .and_then(move |body: bytes::Bytes| dispatch_action(action.clone(), body))
        .boxed()
}

/// The 413 response for a body over [`MAX_BODY_BYTES`], whether declared in
/// the content-length header or buffered past the cap.
fn body_limit_error() -> warp::reply::Response {
    json_error(
        warp::http::StatusCode::PAYLOAD_TOO_LARGE,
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
/// Returns [`crate::AdminError::InsecureConfiguration`] when the
/// configuration violates the fail-closed policy.
pub async fn serve_admin<F>(
    config: AdminServerConfig,
    sources: AdminSources,
    shutdown: F,
) -> Result<(), crate::AdminError>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    crate::state::validate_admin_config(&config)?;

    let token = match config.token.as_deref() {
        Some(token) => token.to_string(),
        None => {
            let token = ephemeral_token();
            tracing::info!(
                target: "neo::admin",
                token = %token,
                "admin console: generated ephemeral token (loopback bind, valid for this boot only)"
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
    routes: impl warp::Filter<Extract = impl warp::Reply, Error = Infallible>
    + Clone
    + Send
    + Sync
    + 'static,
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
        let connection_routes = warp::service(routes.clone());
        let mut closed = closed.clone();
        open.spawn(async move {
            let _slot = slot;
            let connection_routes = connection_routes;
            let service = service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
                let mut routes = connection_routes.clone();
                async move {
                    // The routes take the client from this extension: the TCP
                    // peer, never an address named by a header the client wrote.
                    request.extensions_mut().insert(remote);
                    routes.call(request).await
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

/// Builds the full route tree (public UI + protected API), including the
/// rejection renderer so tests and production share the same surface.
///
/// Every route is boxed as it is built: the plain combinator types grow
/// quadratically with the route count and overflow trait resolution once
/// method guards and body limits are layered on. `BoxedFilter` erases the
/// internal chain without changing behavior.
pub(crate) fn routes(
    state: Arc<AdminState>,
) -> impl Filter<Extract = impl warp::Reply, Error = std::convert::Infallible> + Clone {
    let index = warp::path::end().map(ui_index).boxed();
    let healthz = warp::path("healthz")
        .and(warp::path::end())
        .map(|| json_ok(json!({"ok": true})))
        .boxed();

    let api = api_routes(state);

    // Security headers apply to every response, including rejections: the
    // UI document previously set them per-route, the API responses gained
    // them here. `no-store` keeps node data out of any intermediary cache.
    index
        .or(healthz)
        .or(api)
        .recover(handle_rejection)
        .with(warp::reply::with::header(
            "x-content-type-options",
            "nosniff",
        ))
        .with(warp::reply::with::header("cache-control", "no-store"))
        .with(warp::reply::with::header("referrer-policy", "no-referrer"))
        .with(warp::reply::with::header("x-frame-options", "DENY"))
}

fn ui_index() -> warp::reply::Response {
    use warp::http::header::CONTENT_SECURITY_POLICY;
    use warp::reply::Reply;
    warp::reply::with_header(
        warp::reply::html(INDEX_HTML),
        CONTENT_SECURITY_POLICY,
        UI_CSP,
    )
    .into_response()
}

fn api_routes(
    state: Arc<AdminState>,
) -> impl Filter<Extract = impl warp::Reply, Error = warp::Rejection> + Clone {
    let auth = require_auth(state.auth.clone());
    let actions = state.sources.actions.clone();
    let state_filter = warp::any().map(move || state.clone());

    // Every GET route is terminated with `path::end()` so a path segment
    // prefix can never shadow a deeper POST action route (e.g.
    // `/api/signers` must not swallow `/api/signers/configure`).
    let overview = warp::path("api")
        .and(warp::path("overview"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_overview)
        .boxed();

    // GET/PUT share one route: dispatching on the method inside the handler
    // avoids warp's method-filter rejection precedence hiding body errors.
    // The body is parsed manually so GET (empty body) never rejects.
    let config = warp::path("api")
        .and(warp::path("config"))
        .and(warp::path::end())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(warp::method())
        .and(limited_body())
        .and_then(config_handler)
        .boxed();

    let keys = warp::path("api")
        .and(warp::path("keys"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_keys)
        .boxed();

    let signers = warp::path("api")
        .and(warp::path("signers"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_signers)
        .boxed();

    let tee = warp::path("api")
        .and(warp::path("tee"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_tee)
        .boxed();

    let peers = warp::path("api")
        .and(warp::path("peers"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_peers)
        .boxed();

    let logs = warp::path("api")
        .and(warp::path("logs"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_logs)
        .boxed();

    let metrics = warp::path("api")
        .and(warp::path("metrics"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_metrics)
        .boxed();

    // Embedder-shaped JSON reports: node roles, monitoring (telemetry +
    // Better Stack), and the AI agent console. Also terminated with
    // `path::end()` so the GET report never shadows the deeper POST
    // action routes (`/api/roles/configure`, `/api/ai-agent/diagnose`).
    let roles = warp::path("api")
        .and(warp::path("roles"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_roles)
        .boxed();

    let monitoring = warp::path("api")
        .and(warp::path("monitoring"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_monitoring)
        .boxed();

    let ai_agent = warp::path("api")
        .and(warp::path("ai-agent"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_ai_agent)
        .boxed();

    let backup = warp::path("api")
        .and(warp::path("backup"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_backup)
        .boxed();

    let storage = warp::path("api")
        .and(warp::path("storage"))
        .and(warp::path::end())
        .and(warp::get())
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_storage)
        .boxed();

    // Operator actions: POST endpoints whose side effects live in the
    // embedder. Each dispatches a JSON body to the matching action source.
    let wallet_create = action_route(
        &["wallet", "create"],
        auth.clone(),
        actions.create_wallet.clone(),
    );
    let wallet_open = action_route(
        &["wallet", "open"],
        auth.clone(),
        actions.open_wallet.clone(),
    );
    let wallet_attach = action_route(
        &["wallet", "attach"],
        auth.clone(),
        actions.attach_node_wallet.clone(),
    );
    let rotate_rpc = action_route(
        &["security", "rotate-rpc-credentials"],
        auth.clone(),
        actions.rotate_rpc_credentials.clone(),
    );
    let signers_configure = action_route(
        &["signers", "configure"],
        auth.clone(),
        actions.configure_signer_service.clone(),
    );
    // Role / telemetry / AI-agent actions follow the same dispatch envelope.
    let roles_configure = action_route(
        &["roles", "configure"],
        auth.clone(),
        actions.configure_role.clone(),
    );
    let telemetry_configure = action_route(
        &["telemetry", "configure"],
        auth.clone(),
        actions.configure_telemetry.clone(),
    );
    let ai_agent_diagnose = action_route(
        &["ai-agent", "diagnose"],
        auth.clone(),
        actions.diagnose_ai_agent.clone(),
    );
    let backup_start = action_route(
        &["backup", "start"],
        auth.clone(),
        actions.start_backup.clone(),
    );
    let storage_measure = action_route(
        &["storage", "measure"],
        auth.clone(),
        actions.measure_storage.clone(),
    );
    let peers_setban = action_route(
        &["peers", "setban"],
        auth.clone(),
        actions.set_peer_ban.clone(),
    );

    overview
        .or(config)
        .or(keys)
        .or(signers)
        .or(tee)
        .or(peers)
        .or(logs)
        .or(metrics)
        .or(roles)
        .or(monitoring)
        .or(ai_agent)
        .or(backup)
        .or(storage)
        .or(wallet_create)
        .or(wallet_open)
        .or(wallet_attach)
        .or(rotate_rpc)
        .or(signers_configure)
        .or(roles_configure)
        .or(telemetry_configure)
        .or(ai_agent_diagnose)
        .or(backup_start)
        .or(storage_measure)
        .or(peers_setban)
}

async fn config_handler(
    state: Arc<AdminState>,
    method: warp::http::Method,
    body: bytes::Bytes,
) -> Result<warp::reply::Response, warp::Rejection> {
    // Second line of defense for GETs without a content-length header and
    // chunked uploads: the buffered body must fit the same cap.
    if body.len() > MAX_BODY_BYTES as usize {
        return Ok(body_limit_error());
    }
    if method == warp::http::Method::GET {
        return get_config(state).await;
    }
    if method == warp::http::Method::PUT {
        let request: ConfigPatchRequest = match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(error) => {
                return Ok(json_error(
                    warp::http::StatusCode::BAD_REQUEST,
                    format!("invalid request body: {error}"),
                ));
            }
        };
        return put_config(state, request).await;
    }
    Ok(json_error(
        warp::http::StatusCode::METHOD_NOT_ALLOWED,
        "use GET to view or PUT to change the profile".to_string(),
    ))
}

#[derive(serde::Deserialize)]
struct ConfigPatchRequest {
    changes: Vec<ConfigChange>,
}

fn require_auth(
    auth: Arc<AdminAuth>,
) -> impl Filter<Extract = (), Error = warp::Rejection> + Clone {
    warp::header::<String>("authorization")
        // The TCP peer, inserted into the request by `serve_http1`.
        .and(warp::ext::optional::<SocketAddr>())
        .and(warp::header::optional::<String>("x-forwarded-for"))
        .and(warp::any().map(move || auth.clone()))
        .and_then(
            |header: String,
             remote: Option<std::net::SocketAddr>,
             forwarded_for: Option<String>,
             auth: Arc<AdminAuth>| async move {
                let source = match auth.client_source(remote, forwarded_for.as_deref()) {
                    Ok(source) => source,
                    Err(ForbiddenSource) => return Err(warp::reject::custom(ForbiddenSource)),
                };
                let decision = match header.strip_prefix("Bearer ") {
                    Some(token) => auth.authorize(token, source),
                    None => AuthDecision::Rejected,
                };
                match decision {
                    AuthDecision::Authorized => Ok(()),
                    AuthDecision::Rejected => Err(warp::reject::custom(Unauthorized)),
                    AuthDecision::Throttled(retry_after_ms) => {
                        Err(warp::reject::custom(AuthThrottled(retry_after_ms)))
                    }
                }
            },
        )
        // `and_then` wraps the closure output in a one-tuple; unwrap it so the
        // filter composes as "extracts nothing".
        .untuple_one()
}

/// Convenience constructor used by this crate's and the embedder's tests.
#[cfg(test)]
pub(crate) fn snapshot_store_for_testing() -> crate::state::NodeSnapshotStore {
    crate::state::NodeSnapshotStore::new(test_snapshot())
}

#[cfg(test)]
fn test_snapshot() -> crate::state::NodeSnapshot {
    use crate::state::NodeSnapshot;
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
        privacy_enabled: false,
        tee_enabled: false,
        disk_free_gb: None,
        disk_total_gb: None,
    }
}
