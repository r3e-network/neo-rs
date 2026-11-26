//! HTTP surface: routes, handlers, and rejection rendering.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::{AdminAuth, AuthDecision, AuthThrottled, ForbiddenSource, Unauthorized};
use crate::config_api::{self, ConfigChange};
use crate::state::{AdminAction, AdminServerConfig, AdminSources, SNAPSHOT_STALE_AFTER_SECS};
use serde_json::json;
use warp::Filter;

/// Hard cap for request bodies on the writing routes (config patches and
/// operator actions). Everything the console accepts is a small JSON
/// document; larger uploads are refused with 413 before the body is read.
const MAX_BODY_BYTES: u64 = 64 * 1024;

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

    let routes = routes(state);
    let (_, server) =
        warp::serve(routes).bind_with_graceful_shutdown((config.bind, config.port), async move {
            shutdown.await;
        });
    server.await;
    Ok(())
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
        .and(body_limit())
        .and(warp::body::bytes())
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

    // Operator actions: POST endpoints whose side effects live in the
    // embedder. Each dispatches a JSON body to the matching action source.
    let wallet_create = warp::path("api")
        .and(warp::path("wallet"))
        .and(warp::path("create"))
        .and(warp::post())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.create_wallet.clone(), body)
        })
        .boxed();

    let wallet_open = warp::path("api")
        .and(warp::path("wallet"))
        .and(warp::path("open"))
        .and(warp::post())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.open_wallet.clone(), body)
        })
        .boxed();

    let wallet_attach = warp::path("api")
        .and(warp::path("wallet"))
        .and(warp::path("attach"))
        .and(warp::post())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.attach_node_wallet.clone(), body)
        })
        .boxed();

    let rotate_rpc = warp::path("api")
        .and(warp::path("security"))
        .and(warp::path("rotate-rpc-credentials"))
        .and(warp::post())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.rotate_rpc_credentials.clone(), body)
        })
        .boxed();

    let signers_configure = warp::path("api")
        .and(warp::path("signers"))
        .and(warp::path("configure"))
        .and(warp::post())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.configure_signer_service.clone(), body)
        })
        .boxed();

    // Role / telemetry / AI-agent actions follow the same dispatch envelope.
    let roles_configure = warp::path("api")
        .and(warp::path("roles"))
        .and(warp::path("configure"))
        .and(warp::post())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.configure_role.clone(), body)
        })
        .boxed();

    let telemetry_configure = warp::path("api")
        .and(warp::path("telemetry"))
        .and(warp::path("configure"))
        .and(warp::post())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.configure_telemetry.clone(), body)
        })
        .boxed();

    let ai_agent_diagnose = warp::path("api")
        .and(warp::path("ai-agent"))
        .and(warp::path("diagnose"))
        .and(warp::post())
        .and(auth.clone())
        .and(state_filter.clone())
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.diagnose_ai_agent.clone(), body)
        })
        .boxed();

    let backup_start = warp::path("api")
        .and(warp::path("backup"))
        .and(warp::path("start"))
        .and(warp::post())
        .and(auth)
        .and(state_filter)
        .and(body_limit())
        .and(warp::body::bytes())
        .and_then(|state: Arc<AdminState>, body: warp::hyper::body::Bytes| {
            dispatch_action(state.sources.actions.start_backup.clone(), body)
        })
        .boxed();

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
        .or(wallet_create)
        .or(wallet_open)
        .or(wallet_attach)
        .or(rotate_rpc)
        .or(signers_configure)
        .or(roles_configure)
        .or(telemetry_configure)
        .or(ai_agent_diagnose)
        .or(backup_start)
}

async fn config_handler(
    state: Arc<AdminState>,
    method: warp::http::Method,
    body: warp::hyper::body::Bytes,
) -> Result<warp::reply::Response, warp::Rejection> {
    // Second line of defense for GETs without a content-length header and
    // chunked uploads: the buffered body must fit the same cap.
    if body.len() > MAX_BODY_BYTES as usize {
        return Ok(json_error(
            warp::http::StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body exceeds the {MAX_BODY_BYTES} byte console limit"),
        ));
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
        .and(warp::addr::remote())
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

async fn get_overview(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    let snapshot = state.sources.snapshot.read().await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stale = now.saturating_sub(snapshot.updated_at_unix) > SNAPSHOT_STALE_AFTER_SECS;
    let uptime_secs = now.saturating_sub(snapshot.started_at_unix);
    Ok(json_ok(json!({
        "snapshot": snapshot,
        "stale": stale,
        "uptime_secs": uptime_secs,
        "server_time_unix": now,
    })))
}

async fn get_config(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    match config_api::load_config_view(&state.sources.config.path) {
        Ok(view) => Ok(json_ok(json!({
            "path": state.sources.config.path.display().to_string(),
            "tree": view.tree,
            "raw_masked": view.raw_masked,
        }))),
        Err(message) => Ok(json_error(
            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
            message,
        )),
    }
}

async fn put_config(
    state: Arc<AdminState>,
    request: ConfigPatchRequest,
) -> Result<warp::reply::Response, warp::Rejection> {
    match config_api::apply_config_changes(
        &state.sources.config.path,
        &request.changes,
        state.sources.config.validator.as_ref(),
    ) {
        Ok(report) => Ok(json_ok(serde_json::to_value(report).unwrap_or_default())),
        Err(message) => Ok(json_error(warp::http::StatusCode::BAD_REQUEST, message)),
    }
}

async fn get_keys(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    let report = (state.sources.keys)();
    Ok(json_ok(serde_json::to_value(&report).unwrap_or_default()))
}

async fn get_signers(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    let report = state.sources.signers.clone();
    Ok(json_ok(serde_json::to_value(&report).unwrap_or_default()))
}

async fn get_tee(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    let report = state.sources.tee.clone();
    Ok(json_ok(serde_json::to_value(&report).unwrap_or_default()))
}

async fn get_peers(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    match state.sources.peers.as_ref() {
        Some(store) => {
            let peers = store.read().await;
            Ok(json_ok(json!({
                "available": true,
                "count": peers.len(),
                "peers": peers,
            })))
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "peer table is not available on this node".to_string(),
        )),
    }
}

async fn get_logs(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    match state.sources.logs.as_ref() {
        Some(logs) => {
            let report = logs();
            Ok(json_ok(serde_json::to_value(&report).unwrap_or_default()))
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "log tail is not available on this node".to_string(),
        )),
    }
}

async fn get_metrics(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    use warp::reply::Reply;
    match state.sources.metrics.as_ref() {
        Some(metrics) => {
            let text = metrics();
            // Same exposition shape as the health endpoint: plain text with
            // the Prometheus content type.
            Ok(warp::reply::with_header(
                text,
                "content-type",
                "text/plain; version=0.0.4; charset=utf-8",
            )
            .into_response())
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "metrics collection is not enabled on this node".to_string(),
        )),
    }
}

async fn get_roles(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    match state.sources.roles.as_ref() {
        Some(source) => {
            let report = source();
            Ok(json_ok(report))
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "roles report is not available on this node".to_string(),
        )),
    }
}

async fn get_monitoring(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    match state.sources.monitoring.as_ref() {
        Some(source) => {
            let report = source();
            Ok(json_ok(report))
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "monitoring report is not available on this node".to_string(),
        )),
    }
}

async fn get_ai_agent(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    match state.sources.ai_agent.as_ref() {
        Some(source) => {
            let report = source();
            Ok(json_ok(report))
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "AI agent report is not available on this node".to_string(),
        )),
    }
}

async fn get_backup(state: Arc<AdminState>) -> Result<warp::reply::Response, warp::Rejection> {
    match state.sources.backup.as_ref() {
        Some(source) => Ok(json_ok(source())),
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "storage backup is not available on this node".to_string(),
        )),
    }
}

/// Runs one operator action: an empty body counts as `{}`; the sync closure
/// executes on the blocking pool (NEP-2 scrypt and TOML writes are CPU/IO
/// bound); failures render as HTTP 400 with the embedder's message.
async fn dispatch_action(
    action: Option<AdminAction>,
    body: warp::hyper::body::Bytes,
) -> Result<warp::reply::Response, warp::Rejection> {
    // Second line of defense for requests without a content-length header
    // and chunked uploads: the buffered body must fit the same cap.
    if body.len() > MAX_BODY_BYTES as usize {
        return Ok(json_error(
            warp::http::StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body exceeds the {MAX_BODY_BYTES} byte console limit"),
        ));
    }
    let Some(action) = action else {
        return Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "action is not available on this node".to_string(),
        ));
    };
    let params: serde_json::Value = if body.is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(params) => params,
            Err(error) => {
                return Ok(json_error(
                    warp::http::StatusCode::BAD_REQUEST,
                    format!("invalid request body: {error}"),
                ));
            }
        }
    };
    let outcome = tokio::task::spawn_blocking(move || action(params)).await;
    match outcome {
        Ok(Ok(data)) => Ok(json_ok(json!({ "ok": true, "data": data }))),
        Ok(Err(message)) => Ok(json_error(warp::http::StatusCode::BAD_REQUEST, message)),
        Err(error) => Ok(json_error(
            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("action failed: {error}"),
        )),
    }
}

fn json_ok(value: serde_json::Value) -> warp::reply::Response {
    use warp::reply::Reply;
    warp::reply::with_status(warp::reply::json(&value), warp::http::StatusCode::OK).into_response()
}

fn json_error(status: warp::http::StatusCode, message: String) -> warp::reply::Response {
    use warp::reply::Reply;
    warp::reply::with_status(warp::reply::json(&json!({"error": message})), status).into_response()
}

async fn handle_rejection(
    rejection: warp::Rejection,
) -> Result<warp::reply::Response, std::convert::Infallible> {
    use warp::reply::Reply;
    if let Some(throttled) = rejection.find::<AuthThrottled>() {
        // Ceiling to whole seconds for the `Retry-After` header.
        let retry_after_secs = u64::div_ceil(throttled.0, 1000);
        return Ok(warp::reply::with_header(
            json_error(
                warp::http::StatusCode::TOO_MANY_REQUESTS,
                "too many failed attempts; retry later".to_string(),
            ),
            "retry-after",
            retry_after_secs.to_string(),
        )
        .into_response());
    }
    if rejection.find::<ForbiddenSource>().is_some() {
        // Checked before the token: the source is refused whatever it presents.
        return Ok(json_error(
            warp::http::StatusCode::FORBIDDEN,
            "admin console accepts requests only through its configured trusted proxy".to_string(),
        ));
    }
    if rejection.find::<Unauthorized>().is_some()
        || rejection.find::<warp::reject::MissingHeader>().is_some()
        || rejection.find::<warp::reject::InvalidHeader>().is_some()
    {
        return Ok(json_error(
            warp::http::StatusCode::UNAUTHORIZED,
            "missing or invalid admin token".to_string(),
        ));
    }
    if rejection.find::<warp::reject::MethodNotAllowed>().is_some() {
        return Ok(json_error(
            warp::http::StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed".to_string(),
        ));
    }
    if rejection.find::<BodyTooLarge>().is_some() {
        return Ok(json_error(
            warp::http::StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body exceeds the {MAX_BODY_BYTES} byte console limit"),
        ));
    }
    if let Some(error) = rejection.find::<warp::filters::body::BodyDeserializeError>() {
        return Ok(json_error(
            warp::http::StatusCode::BAD_REQUEST,
            format!("invalid request body: {}", error),
        ));
    }
    Ok(json_error(
        warp::http::StatusCode::NOT_FOUND,
        "not found".to_string(),
    ))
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
        version: "0.22.0".to_string(),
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
