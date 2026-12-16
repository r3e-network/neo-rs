//! HTTP route handlers and rejection formatting.

use super::*;

pub(super) async fn get_overview(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    let snapshot = state.sources.snapshot.read().await;
    let now = unix_now();
    let stale = now.saturating_sub(snapshot.updated_at_unix) > SNAPSHOT_STALE_AFTER_SECS;
    let uptime_secs = now.saturating_sub(snapshot.started_at_unix);
    Ok(json_ok(json!({
        "snapshot": snapshot,
        "stale": stale,
        "uptime_secs": uptime_secs,
        "server_time_unix": now,
    })))
}

pub(super) async fn get_config(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    let path = state.sources.config.path.clone();
    let path_display = path.display().to_string();
    match tokio::task::spawn_blocking(move || config_api::load_config_view(&path)).await {
        Ok(Ok(view)) => Ok(json_ok(json!({
            "path": path_display,
            "tree": view.tree,
            "raw_masked": view.raw_masked,
        }))),
        Ok(Err(message)) => Ok(json_error(
            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
            message,
        )),
        Err(error) => Ok(json_error(
            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("config read task failed: {error}"),
        )),
    }
}

pub(super) async fn put_config(
    state: Arc<AdminState>,
    request: ConfigPatchRequest,
) -> Result<warp::reply::Response, warp::Rejection> {
    let path = state.sources.config.path.clone();
    let validator = state.sources.config.validator.clone();
    match tokio::task::spawn_blocking(move || {
        config_api::apply_config_changes(&path, &request.changes, validator.as_ref())
    })
    .await
    {
        Ok(Ok(report)) => Ok(json_report(&report)),
        Ok(Err(message)) => Ok(json_error(warp::http::StatusCode::BAD_REQUEST, message)),
        Err(error) => Ok(json_error(
            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("config update task failed: {error}"),
        )),
    }
}

pub(super) async fn get_keys(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    let keys = Arc::clone(&state.sources.keys);
    Ok(spawn_json_report(move || keys()).await)
}

pub(super) async fn get_signers(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    Ok(json_report(&state.sources.signers))
}

pub(super) async fn get_tee(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    Ok(json_report(&state.sources.tee))
}

pub(super) async fn get_peers(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    match state.sources.peers.as_ref() {
        Some(store) => {
            let table = store.read().await;
            Ok(json_ok(json!({
                "available": true,
                "count": table.peers.len(),
                "peers": table.peers,
                "banned": table.banned,
            })))
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "peer table is not available on this node".to_string(),
        )),
    }
}

pub(super) async fn get_logs(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    match state.sources.logs.as_ref() {
        Some(logs) => {
            let logs = Arc::clone(logs);
            Ok(spawn_json_report(move || logs()).await)
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "log tail is not available on this node".to_string(),
        )),
    }
}

pub(super) async fn get_metrics(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    use warp::reply::Reply;
    match state.sources.metrics.as_ref() {
        Some(metrics) => {
            let metrics = Arc::clone(metrics);
            match tokio::task::spawn_blocking(move || metrics()).await {
                Ok(text) => Ok(warp::reply::with_header(
                    text,
                    "content-type",
                    "text/plain; version=0.0.4; charset=utf-8",
                )
                .into_response()),
                Err(error) => Ok(json_error(
                    warp::http::StatusCode::INTERNAL_SERVER_ERROR,
                    format!("metrics collection failed: {error}"),
                )),
            }
        }
        None => Ok(json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            "metrics collection is not enabled on this node".to_string(),
        )),
    }
}

pub(super) async fn get_roles(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    Ok(spawn_optional_report(state.sources.roles.as_ref(), "roles report").await)
}

pub(super) async fn get_monitoring(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    Ok(spawn_optional_report(state.sources.monitoring.as_ref(), "monitoring report").await)
}

pub(super) async fn get_ai_agent(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    Ok(spawn_optional_report(state.sources.ai_agent.as_ref(), "AI agent report").await)
}

pub(super) async fn get_backup(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    Ok(spawn_optional_report(state.sources.backup.as_ref(), "storage backup").await)
}

pub(super) async fn get_storage(
    state: Arc<AdminState>,
) -> Result<warp::reply::Response, warp::Rejection> {
    Ok(spawn_optional_report(state.sources.storage.as_ref(), "store sizes").await)
}

/// Runs one operator action: an empty body counts as `{}`; the sync closure
/// executes on the blocking pool (NEP-2 scrypt and TOML writes are CPU/IO
/// bound); failures render as HTTP 400 with the embedder's message.
pub(super) async fn dispatch_action(
    action: Option<AdminAction>,
    body: bytes::Bytes,
) -> Result<warp::reply::Response, warp::Rejection> {
    // Second line of defense for requests without a content-length header
    // and chunked uploads: the buffered body must fit the same cap.
    if body.len() > MAX_BODY_BYTES as usize {
        return Ok(body_limit_error());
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

pub(super) fn json_ok(value: serde_json::Value) -> warp::reply::Response {
    use warp::reply::Reply;
    warp::reply::with_status(warp::reply::json(&value), warp::http::StatusCode::OK).into_response()
}

pub(super) fn json_error(status: warp::http::StatusCode, message: String) -> warp::reply::Response {
    use warp::reply::Reply;
    warp::reply::with_status(warp::reply::json(&json!({"error": message})), status).into_response()
}

/// Serves one embedder-supplied JSON report on a blocking worker, or 503 when
/// not provided.
async fn spawn_optional_report(source: Option<&JsonSource>, label: &str) -> warp::reply::Response {
    match source {
        Some(source) => {
            let source = Arc::clone(source);
            match tokio::task::spawn_blocking(move || source()).await {
                Ok(value) => json_ok(value),
                Err(error) => json_error(
                    warp::http::StatusCode::INTERNAL_SERVER_ERROR,
                    format!("report task failed: {error}"),
                ),
            }
        }
        None => json_error(
            warp::http::StatusCode::SERVICE_UNAVAILABLE,
            format!("{label} is not available on this node"),
        ),
    }
}

async fn spawn_json_report<T, F>(f: F) -> warp::reply::Response
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(report) => json_report(&report),
        Err(error) => json_error(
            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("report task failed: {error}"),
        ),
    }
}

/// Serializes a typed report into a JSON 200 response.
pub(super) fn json_report<T: serde::Serialize>(report: &T) -> warp::reply::Response {
    json_ok(serde_json::to_value(report).unwrap_or_default())
}

pub(super) async fn handle_rejection(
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
        return Ok(body_limit_error());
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
