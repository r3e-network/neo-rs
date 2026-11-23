//! HTTP surface: routes, handlers, and rejection rendering.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::{AdminAuth, Unauthorized};
use crate::config_api::{self, ConfigChange};
use crate::state::{AdminServerConfig, AdminSources, SNAPSHOT_STALE_AFTER_SECS};
use serde_json::json;
use warp::Filter;

/// Shared server state.
pub(crate) struct AdminState {
    auth: AdminAuth,
    sources: AdminSources,
}

impl AdminState {
    /// Builds state from a token without starting the server (tests only).
    #[cfg(test)]
    pub(crate) fn new_for_testing(token: &str, sources: AdminSources) -> Self {
        Self {
            auth: AdminAuth::new(token),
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

    let state = Arc::new(AdminState {
        auth: AdminAuth::new(&token),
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
pub(crate) fn routes(
    state: Arc<AdminState>,
) -> impl Filter<Extract = impl warp::Reply, Error = std::convert::Infallible> + Clone {
    let index = warp::path::end().map(ui_index);
    let healthz = warp::path("healthz").map(|| json_ok(json!({"ok": true})));

    let api = api_routes(state);

    index.or(healthz).or(api).recover(handle_rejection)
}

fn ui_index() -> warp::reply::Response {
    use warp::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, X_CONTENT_TYPE_OPTIONS};
    use warp::reply::Reply;
    warp::reply::with_header(
        warp::reply::with_header(
            warp::reply::with_header(
                warp::reply::html(INDEX_HTML),
                CONTENT_SECURITY_POLICY,
                UI_CSP,
            ),
            X_CONTENT_TYPE_OPTIONS,
            "nosniff",
        ),
        CACHE_CONTROL,
        "no-store",
    )
    .into_response()
}

fn api_routes(
    state: Arc<AdminState>,
) -> impl Filter<Extract = impl warp::Reply, Error = warp::Rejection> + Clone {
    let auth = require_auth(state.auth.clone());
    let state_filter = warp::any().map(move || state.clone());

    let overview = warp::path("api")
        .and(warp::path("overview"))
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_overview);

    // GET/PUT share one route: dispatching on the method inside the handler
    // avoids warp's method-filter rejection precedence hiding body errors.
    // The body is parsed manually so GET (empty body) never rejects.
    let config = warp::path("api")
        .and(warp::path("config"))
        .and(auth.clone())
        .and(state_filter.clone())
        .and(warp::method())
        .and(warp::body::bytes())
        .and_then(config_handler);

    let keys = warp::path("api")
        .and(warp::path("keys"))
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_keys);

    let signers = warp::path("api")
        .and(warp::path("signers"))
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_signers);

    let tee = warp::path("api")
        .and(warp::path("tee"))
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_tee);

    let peers = warp::path("api")
        .and(warp::path("peers"))
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_peers);

    let logs = warp::path("api")
        .and(warp::path("logs"))
        .and(auth.clone())
        .and(state_filter.clone())
        .and_then(get_logs);

    let metrics = warp::path("api")
        .and(warp::path("metrics"))
        .and(auth)
        .and(state_filter)
        .and_then(get_metrics);

    overview
        .or(config)
        .or(keys)
        .or(signers)
        .or(tee)
        .or(peers)
        .or(logs)
        .or(metrics)
}

async fn config_handler(
    state: Arc<AdminState>,
    method: warp::http::Method,
    body: warp::hyper::body::Bytes,
) -> Result<warp::reply::Response, warp::Rejection> {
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

fn require_auth(auth: AdminAuth) -> impl Filter<Extract = (), Error = warp::Rejection> + Clone {
    warp::header::<String>("authorization")
        .and(warp::any().map(move || auth.clone()))
        .and_then(|header: String, auth: AdminAuth| async move {
            if let Some(token) = header.strip_prefix("Bearer ")
                && auth.check(token)
            {
                return Ok(());
            }
            Err(warp::reject::custom(Unauthorized))
        })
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
    if rejection.find::<Unauthorized>().is_some()
        || rejection.find::<warp::reject::MissingHeader>().is_some()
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
