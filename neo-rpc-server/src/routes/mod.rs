use super::middleware::{GovernorRateLimiter, RateLimitConfig};
use super::rpc_error::RpcError;
use super::rpc_server::RpcServer;
use super::rpc_server_settings::RpcServerConfig;

use axum::Router;
use axum::extract::{FromRequestParts, Request, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::http::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, ORIGIN, TRANSFER_ENCODING,
    WWW_AUTHENTICATE,
};
use axum::response::{IntoResponse, Response as HttpResponse};
use axum::routing;
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};

mod cors;
mod gate;
#[cfg(test)]
#[path = "gate_tests.rs"]
mod gate_tests;
mod handlers;
#[cfg(all(test, feature = "mcp"))]
mod mcp_tests;
#[cfg(test)]
mod tests;

pub(crate) use cors::BasicAuth;
use cors::{CorsConfig, apply_cors};
pub(crate) use gate::HttpGate;
use handlers::{dispatch_direct_exchange_call, dispatch_direct_rpc_call, handle_post_request};

const MAX_PARAMS_DEPTH: usize = 32;

#[derive(Clone)]
struct RpcFilters {
    server: Weak<RwLock<RpcServer>>,
    disabled: Arc<HashSet<String>>,
    auth: Arc<Option<BasicAuth>>,
    rate_limiter: Option<Arc<GovernorRateLimiter>>,
    cors: Option<CorsConfig>,
    max_batch_size: usize,
}

#[derive(Debug, Default, Deserialize)]
struct RpcQueryParams {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<String>,
}

pub(crate) fn build_rate_limiter(settings: &RpcServerConfig) -> Option<Arc<GovernorRateLimiter>> {
    if settings.max_requests_per_second > 0 {
        Some(Arc::new(GovernorRateLimiter::new(RateLimitConfig {
            max_rps: settings.max_requests_per_second,
            burst: settings.effective_rate_limit_burst(),
        })))
    } else {
        None
    }
}

pub(crate) fn build_rpc_routes(
    handle: Weak<RwLock<RpcServer>>,
    health_system: Weak<neo_system::NeoSystem>,
    disabled: Arc<HashSet<String>>,
    auth: Arc<Option<BasicAuth>>,
    settings: RpcServerConfig,
    rate_limiter: Option<Arc<GovernorRateLimiter>>,
) -> Router {
    let has_auth = auth.is_some();
    let max_batch = settings.max_batch_size;
    let filters = RpcFilters {
        server: handle,
        disabled,
        auth,
        rate_limiter,
        cors: CorsConfig::from_settings(&settings, has_auth),
        max_batch_size: max_batch,
    };

    let max_body_len = max_post_body_len(&settings);
    let max_query = settings.max_request_body_size as u64;
    let post_filters = filters.clone();
    let get_filters = filters.clone();
    let options_filters = filters.clone();
    let rest_filters = filters;

    let router = Router::new().route(
        "/",
        routing::post(move |req: Request| {
            let filters = post_filters.clone();
            async move {
                // Match warp's content_length_limit semantics: reject missing
                // Content-Length or Transfer-Encoding with 411, and declared
                // lengths above the limit with 413, before polling the body.
                if req.headers().contains_key(TRANSFER_ENCODING) {
                    return StatusCode::LENGTH_REQUIRED.into_response();
                }
                let Some(declared) = req
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                else {
                    return StatusCode::LENGTH_REQUIRED.into_response();
                };
                if declared > max_body_len {
                    return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                }
                let remote = req.extensions().get::<SocketAddr>().copied();
                let origin = req.headers().get(ORIGIN).cloned();
                let authorization = req
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let Ok(body) = axum::body::to_bytes(req.into_body(), max_body_len as usize).await
                else {
                    return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                };
                handle_post_request(filters, remote, origin, authorization, body).await
            }
        })
        .get(move |req: Request| {
            let filters = get_filters.clone();
            async move {
                let remote = req.extensions().get::<SocketAddr>().copied();
                let origin = req.headers().get(ORIGIN).cloned();
                let authorization = req
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let raw_query = req.uri().query().unwrap_or_default().to_string();
                handlers::handle_get_request(
                    filters,
                    remote,
                    origin,
                    authorization,
                    raw_query,
                    max_query,
                )
                .await
            }
        })
        .options(move |req: Request| {
            let filters = options_filters.clone();
            async move {
                let origin = req.headers().get(ORIGIN).cloned();
                let mut response = HttpResponse::new(Vec::new().into());
                *response.status_mut() = StatusCode::NO_CONTENT;
                apply_cors(&mut response, filters.cors.as_ref(), origin.as_ref());
                response
            }
        }),
    );

    // The server builds its router while holding its write lock. Use the system
    // supplied by the constructor, without reentering the lock at startup or
    // during probes. Both weak handles must still belong to a live RPC service.
    let probe = |field: &'static str, check_indexers: bool| {
        let server = rest_filters.server.clone();
        let system = health_system.clone();
        let auth = Arc::clone(&rest_filters.auth);
        let limiter = rest_filters.rate_limiter.clone();
        routing::get(move |req: Request| {
            let response =
                check_discovery_auth_and_rate_limit(&req, auth.as_ref(), limiter.as_deref())
                    .unwrap_or_else(|| {
                        let status =
                            server
                                .upgrade()
                                .zip(system.upgrade())
                                .map(|(_server, system)| {
                                    check_rpc_probe_status(system.as_ref(), check_indexers)
                                });
                        rpc_probe_response(field, status)
                    });
            std::future::ready(response)
        })
    };
    let live = probe("live", false);
    let ready = probe("ready", true);
    attach_rest_v1_routes(router, rest_filters)
        .route("/livez", live)
        .route("/readyz", ready)
        .layer(axum::middleware::from_fn(request_id_middleware))
}

fn check_rpc_probe_status(
    system: &neo_system::NeoSystem,
    check_indexers: bool,
) -> Result<(), &'static str> {
    if system.is_persistence_poisoned() {
        return Err("persistence_poisoned");
    }
    if check_indexers {
        if system.is_draining() {
            return Err("draining");
        }
        let app_logs_bad = system
            .get_service::<crate::application_logs::ApplicationLogsService>()
            .ok()
            .flatten()
            .is_some_and(|svc| svc.is_disabled() || svc.error_count() > 0);
        let tokens_bad = system
            .get_service::<crate::tokens_tracker::TokensTrackerService>()
            .ok()
            .flatten()
            .is_some_and(|svc| svc.is_disabled() || svc.error_count() > 0);
        if app_logs_bad || tokens_bad {
            return Err("indexer_unhealthy");
        }
    }
    Ok(())
}

fn rpc_probe_response(
    field: &'static str,
    status: Option<Result<(), &'static str>>,
) -> HttpResponse {
    let (code, body) = match status {
        Some(Ok(())) => (StatusCode::OK, json!({(field):true})),
        Some(Err(reason)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({(field):false,"reason":reason}),
        ),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({(field):false,"reason":"rpc_server_unavailable"}),
        ),
    };
    (code, axum::Json(body)).into_response()
}

fn resolve_request_id(headers: &axum::http::HeaderMap) -> String {
    static NEXT_REQ_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    if let Some(raw) = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
    {
        return raw.to_string();
    }
    format!(
        "neo-{:016x}",
        NEXT_REQ_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

async fn request_id_middleware(req: Request, next: axum::middleware::Next) -> HttpResponse {
    use tracing::Instrument as _;
    let req_id = resolve_request_id(req.headers());
    let span = tracing::debug_span!(
        "rpc_http",
        request_id = %req_id,
        method = %req.method(),
        path = %req.uri().path()
    );
    let mut resp = next.run(req).instrument(span).await;
    if let Ok(value) = HeaderValue::from_str(&req_id) {
        resp.headers_mut().insert("x-request-id", value);
    }
    if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        resp.headers_mut()
            .entry(axum::http::header::X_CONTENT_TYPE_OPTIONS)
            .or_insert(HeaderValue::from_static("nosniff"));
        resp.headers_mut()
            .entry(axum::http::header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("no-store"));
    }
    resp
}

async fn dispatch_rest_rpc(
    filters: RpcFilters,
    req: Request,
    method: &'static str,
    params: Vec<Value>,
) -> HttpResponse {
    let remote = req.extensions().get::<SocketAddr>().copied();
    let origin = req.headers().get(ORIGIN).cloned();
    let authorization = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    dispatch_direct_rpc_call(filters, remote, origin, authorization, method, params).await
}

const MAX_RECONCILE_BODY_BYTES: usize = 64 * 1024;
/// Maximum JSON request body size for `POST /api/v1/transactions/validate`
/// (`MAX_TRANSACTION_SIZE = 102,400` bytes -> ~137 KiB Base64 + JSON wrapper).
const MAX_VALIDATE_TX_BODY_BYTES: usize = 192 * 1024;

#[derive(Debug, Default, Deserialize)]
struct TransferFilterQuery {
    #[serde(default, alias = "assets")]
    asset: Option<String>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    verified_only: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct TransferRangeQuery {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default, alias = "assets")]
    asset: Option<String>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    verified_only: Option<String>,
}

fn filter_object_from_query(
    asset: Option<String>,
    address: Option<String>,
    verified_only: Option<String>,
) -> Option<Value> {
    let mut map = Map::new();
    if let Some(a) = asset {
        map.insert("asset".to_string(), Value::String(a));
    }
    if let Some(a) = address {
        map.insert("address".to_string(), Value::String(a));
    }
    if let Some(v) = verified_only {
        map.insert("verified_only".to_string(), Value::String(v));
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

async fn dispatch_rest_exchange(
    filters: RpcFilters,
    req: Request,
    method: &'static str,
    params: Vec<Value>,
    callback: fn(&RpcServer, &[Value]) -> Result<Value, RpcError>,
) -> HttpResponse {
    let remote = req.extensions().get::<SocketAddr>().copied();
    let origin = req.headers().get(ORIGIN).cloned();
    let authorization = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    dispatch_direct_exchange_call(
        filters,
        remote,
        origin,
        authorization,
        method,
        params,
        callback,
    )
    .await
}

fn rest_rejected_response(
    filters: &RpcFilters,
    remote: Option<SocketAddr>,
    origin: Option<&HeaderValue>,
    error: RpcError,
) -> HttpResponse {
    let client_ip = remote.map_or(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        |addr| addr.ip(),
    );
    let mut resp =
        if let Some(outcome) = handlers::charge_standard_rate_limit(filters, Some(client_ip)) {
            build_http_response_body(outcome.response, outcome.unauthorized, false)
        } else {
            build_http_response(
                Some(error_response(Some(Value::from(1)), error)),
                false,
                false,
            )
        };
    apply_cors(&mut resp, filters.cors.as_ref(), origin);
    resp
}

async fn dispatch_rest_reconcile_balances(filters: RpcFilters, req: Request) -> HttpResponse {
    // Match `POST /` framing checks so chunked or oversized bodies cannot
    // bypass HttpGate body deadlines or allocate memory before rejection.
    if req.headers().contains_key(TRANSFER_ENCODING) {
        return StatusCode::LENGTH_REQUIRED.into_response();
    }
    let Some(declared) = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    else {
        return StatusCode::LENGTH_REQUIRED.into_response();
    };
    if declared > MAX_RECONCILE_BODY_BYTES as u64 {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let remote = req.extensions().get::<SocketAddr>().copied();
    let origin = req.headers().get(ORIGIN).cloned();
    let authorization = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let Ok(body_bytes) = axum::body::to_bytes(req.into_body(), MAX_RECONCILE_BODY_BYTES).await
    else {
        let mut resp = build_http_response(
            Some(error_response(
                Some(Value::from(1)),
                RpcError::invalid_params().with_data("request body exceeds 64 KiB limit"),
            )),
            false,
            false,
        );
        *resp.status_mut() = StatusCode::PAYLOAD_TOO_LARGE;
        apply_cors(&mut resp, filters.cors.as_ref(), origin.as_ref());
        return resp;
    };
    let parsed: Result<Value, _> = serde_json::from_slice(&body_bytes);
    let addresses = match parsed {
        Ok(val) if exceeds_max_depth(&val, MAX_PARAMS_DEPTH) => {
            return rest_rejected_response(
                &filters,
                remote,
                origin.as_ref(),
                RpcError::invalid_params().with_data("request JSON exceeds maximum depth"),
            );
        }
        Ok(Value::Object(mut obj)) => obj.remove("addresses").unwrap_or(Value::Null),
        Ok(Value::Array(arr)) => Value::Array(arr),
        _ => Value::Null,
    };
    dispatch_direct_exchange_call(
        filters,
        remote,
        origin,
        authorization,
        "experimental_getbatchnep17balances",
        vec![addresses],
        crate::exchange_api::get_batch_nep17_balances,
    )
    .await
}

async fn dispatch_rest_validate_transaction(filters: RpcFilters, req: Request) -> HttpResponse {
    if req.headers().contains_key(TRANSFER_ENCODING) {
        return StatusCode::LENGTH_REQUIRED.into_response();
    }
    let Some(declared) = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    else {
        return StatusCode::LENGTH_REQUIRED.into_response();
    };
    if declared > MAX_VALIDATE_TX_BODY_BYTES as u64 {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let remote = req.extensions().get::<SocketAddr>().copied();
    let origin = req.headers().get(ORIGIN).cloned();
    let authorization = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let Ok(body_bytes) = axum::body::to_bytes(req.into_body(), MAX_VALIDATE_TX_BODY_BYTES).await
    else {
        let mut resp = build_http_response(
            Some(error_response(
                Some(Value::from(1)),
                RpcError::invalid_params().with_data("request body exceeds 192 KiB limit"),
            )),
            false,
            false,
        );
        *resp.status_mut() = StatusCode::PAYLOAD_TOO_LARGE;
        apply_cors(&mut resp, filters.cors.as_ref(), origin.as_ref());
        return resp;
    };
    let parsed: Result<Value, _> = serde_json::from_slice(&body_bytes);
    let params = match parsed {
        Ok(val) if exceeds_max_depth(&val, MAX_PARAMS_DEPTH) => {
            return rest_rejected_response(
                &filters,
                remote,
                origin.as_ref(),
                RpcError::invalid_params().with_data("request JSON exceeds maximum depth"),
            );
        }
        Ok(Value::Object(mut obj)) => {
            let tx = obj.remove("tx").unwrap_or(Value::Null);
            match obj.remove("simulate") {
                Some(sim) => vec![tx, sim],
                None => vec![tx],
            }
        }
        Ok(Value::String(tx)) => vec![Value::String(tx)],
        _ => vec![Value::Null],
    };
    dispatch_direct_exchange_call(
        filters,
        remote,
        origin,
        authorization,
        "experimental_validaterawtransaction",
        params,
        crate::exchange_api::validate_raw_transaction,
    )
    .await
}

// Both transaction views share the status method's access and rate limits.
fn transaction_view(
    filters: RpcFilters,
    callback: fn(&RpcServer, &[Value]) -> Result<Value, RpcError>,
) -> routing::MethodRouter {
    routing::get(
        move |axum::extract::Path(hash): axum::extract::Path<String>, req: Request| {
            dispatch_rest_exchange(
                filters.clone(),
                req,
                "experimental_gettransactionstatus",
                vec![Value::String(hash)],
                callback,
            )
        },
    )
}

fn attach_rest_v1_routes(router: Router, filters: RpcFilters) -> Router {
    let f_height = filters.clone();
    let f_version = filters.clone();
    let f_state = filters.clone();
    let f_mempool = filters.clone();
    let f_fees = filters.clone();
    let f_peers = filters.clone();
    let f_committee = filters.clone();
    let f_validators = filters.clone();
    let f_contract = filters.clone();
    let f_block = filters.clone();
    let f_block_logs = filters.clone();
    let f_block_transfers = filters.clone();
    let f_block_transfers_range = filters.clone();
    let f_reconcile_balances = filters.clone();
    let f_validate_tx = filters.clone();
    let f_tx = filters.clone();
    let f_log = filters.clone();

    router
        .route(
            "/api/v1/height",
            routing::get(move |req: Request| {
                let f = f_height.clone();
                async move { dispatch_rest_rpc(f, req, "getblockcount", Vec::new()).await }
            }),
        )
        .route(
            "/api/v1/version",
            routing::get(move |req: Request| {
                let f = f_version.clone();
                async move { dispatch_rest_rpc(f, req, "getversion", Vec::new()).await }
            }),
        )
        .route(
            "/api/v1/stateheight",
            routing::get(move |req: Request| {
                let f = f_state.clone();
                async move { dispatch_rest_rpc(f, req, "getstateheight", Vec::new()).await }
            }),
        )
        .route(
            "/api/v1/mempool",
            routing::get(move |req: Request| {
                let f = f_mempool.clone();
                async move { dispatch_rest_rpc(f, req, "getrawmempool", Vec::new()).await }
            }),
        )
        .route(
            "/api/v1/fees",
            routing::get(move |req: Request| {
                let f = f_fees.clone();
                async move {
                    dispatch_rest_exchange(
                        f,
                        req,
                        "experimental_getfeeinfo",
                        Vec::new(),
                        crate::exchange_api::get_fee_info,
                    )
                    .await
                }
            }),
        )
        .route(
            "/api/v1/reconcile/balances",
            routing::post(move |req: Request| {
                let f = f_reconcile_balances.clone();
                async move { dispatch_rest_reconcile_balances(f, req).await }
            }),
        )
        .route(
            "/api/v1/peers",
            routing::get(move |req: Request| {
                let f = f_peers.clone();
                async move { dispatch_rest_rpc(f, req, "getconnectioncount", Vec::new()).await }
            }),
        )
        .route(
            "/api/v1/committee",
            routing::get(move |req: Request| {
                let f = f_committee.clone();
                async move { dispatch_rest_rpc(f, req, "getcommittee", Vec::new()).await }
            }),
        )
        .route(
            "/api/v1/validators",
            routing::get(move |req: Request| {
                let f = f_validators.clone();
                async move { dispatch_rest_rpc(f, req, "getnextblockvalidators", Vec::new()).await }
            }),
        )
        .route(
            "/api/v1/contracts/{hash}",
            routing::get(
                move |axum::extract::Path(hash): axum::extract::Path<String>, req: Request| {
                    let f = f_contract.clone();
                    async move {
                        dispatch_rest_rpc(f, req, "getcontractstate", vec![Value::String(hash)])
                            .await
                    }
                },
            ),
        )
        .route(
            "/api/v1/blocks/transfers",
            routing::get(move |req: Request| {
                let f = f_block_transfers_range.clone();
                async move {
                    let query: TransferRangeQuery = match req.uri().query() {
                        None | Some("") => TransferRangeQuery::default(),
                        Some(raw) => match serde_urlencoded::from_str(raw) {
                            Ok(parsed) => parsed,
                            Err(_) => {
                                let remote = req.extensions().get::<SocketAddr>().copied();
                                let origin = req.headers().get(ORIGIN).cloned();
                                return rest_rejected_response(
                                    &f,
                                    remote,
                                    origin.as_ref(),
                                    RpcError::invalid_params()
                                        .with_data("malformed URL query parameters"),
                                );
                            }
                        },
                    };
                    let mut params = vec![
                        query.from.map_or(Value::Null, Value::String),
                        query.to.map_or(Value::Null, Value::String),
                    ];
                    if let Some(filter) =
                        filter_object_from_query(query.asset, query.address, query.verified_only)
                    {
                        params.push(filter);
                    }
                    dispatch_rest_exchange(
                        f,
                        req,
                        "experimental_getblocktransfersrange",
                        params,
                        crate::exchange_api::get_block_transfers_range,
                    )
                    .await
                }
            }),
        )
        .route(
            "/api/v1/blocks/{id}",
            routing::get(
                move |axum::extract::Path(id): axum::extract::Path<String>, req: Request| {
                    let f = f_block.clone();
                    async move {
                        let block_id = id
                            .parse::<u32>()
                            .map_or_else(|_| Value::String(id), |h| json!(h));
                        dispatch_rest_rpc(f, req, "getblock", vec![block_id, Value::from(1)]).await
                    }
                },
            ),
        )
        .route(
            "/api/v1/blocks/{id}/applicationlogs",
            routing::get(
                move |axum::extract::Path(id): axum::extract::Path<String>, req: Request| {
                    let f = f_block_logs.clone();
                    async move {
                        let block_id = id
                            .parse::<u32>()
                            .map_or_else(|_| Value::String(id), |h| json!(h));
                        dispatch_rest_exchange(
                            f,
                            req,
                            "experimental_getblockapplicationlogs",
                            vec![block_id],
                            crate::exchange_api::get_block_application_logs,
                        )
                        .await
                    }
                },
            ),
        )
        .route(
            "/api/v1/blocks/{id}/transfers",
            routing::get(
                move |axum::extract::Path(id): axum::extract::Path<String>, req: Request| {
                    let f = f_block_transfers.clone();
                    async move {
                        let query: TransferFilterQuery = match req.uri().query() {
                            None | Some("") => TransferFilterQuery::default(),
                            Some(raw) => match serde_urlencoded::from_str(raw) {
                                Ok(parsed) => parsed,
                                Err(_) => {
                                    let remote = req.extensions().get::<SocketAddr>().copied();
                                    let origin = req.headers().get(ORIGIN).cloned();
                                    return rest_rejected_response(
                                        &f,
                                        remote,
                                        origin.as_ref(),
                                        RpcError::invalid_params()
                                            .with_data("malformed URL query parameters"),
                                    );
                                }
                            },
                        };
                        let block_id = id
                            .parse::<u32>()
                            .map_or_else(|_| Value::String(id), |h| json!(h));
                        let mut params = vec![block_id];
                        if let Some(filter) = filter_object_from_query(
                            query.asset,
                            query.address,
                            query.verified_only,
                        ) {
                            params.push(filter);
                        }
                        dispatch_rest_exchange(
                            f,
                            req,
                            "experimental_getblocktransfers",
                            params,
                            crate::exchange_api::get_block_transfers,
                        )
                        .await
                    }
                },
            ),
        )
        .route(
            "/api/v1/transactions/validate",
            routing::post(move |req: Request| {
                let f = f_validate_tx.clone();
                async move { dispatch_rest_validate_transaction(f, req).await }
            }),
        )
        .route(
            "/api/v1/transactions/{hash}",
            routing::get(
                move |axum::extract::Path(hash): axum::extract::Path<String>, req: Request| {
                    let f = f_tx.clone();
                    async move {
                        dispatch_rest_rpc(
                            f,
                            req,
                            "getrawtransaction",
                            vec![Value::String(hash), Value::from(1)],
                        )
                        .await
                    }
                },
            ),
        )
        .route(
            "/api/v1/transactions/{hash}/status",
            transaction_view(filters.clone(), crate::exchange_api::get_transaction_status),
        )
        .route(
            "/api/v1/transactions/{hash}/receipt",
            transaction_view(filters, crate::exchange_api::get_transaction_receipt),
        )
        .route(
            "/api/v1/applicationlog/{hash}",
            routing::get(
                move |axum::extract::Path(hash): axum::extract::Path<String>, req: Request| {
                    let f = f_log.clone();
                    async move {
                        dispatch_rest_rpc(f, req, "getapplicationlog", vec![Value::String(hash)])
                            .await
                    }
                },
            ),
        )
}

fn check_discovery_auth_and_rate_limit(
    req: &Request,
    auth: &Option<BasicAuth>,
    rate_limiter: Option<&GovernorRateLimiter>,
) -> Option<HttpResponse> {
    if let Some(credentials) = auth.as_ref() {
        let authorization = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if !cors::verify_basic_auth(authorization, credentials) {
            crate::rpc_server::RPC_AUTH_FAILED_TOTAL.inc();
            let peer = req
                .extensions()
                .get::<SocketAddr>()
                .map_or_else(|| "unknown".to_string(), |a| a.ip().to_string());
            tracing::warn!(
                target: "neo::rpc::security",
                peer = %peer,
                path = %req.uri().path(),
                has_auth_header = authorization.is_some(),
                "RPC discovery/probe request rejected: invalid or missing BasicAuth credentials"
            );
            let mut response = HttpResponse::new(Vec::new().into());
            *response.status_mut() = StatusCode::UNAUTHORIZED;
            response.headers_mut().insert(
                WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"neo-rpc\""),
            );
            return Some(response);
        }
    }
    let remote = req.extensions().get::<SocketAddr>().copied();
    if let (Some(limiter), Some(addr)) = (rate_limiter, remote)
        && limiter.check(addr.ip()).is_blocked()
    {
        let body = serde_json::to_vec(&error_response(None, RpcError::too_many_requests()))
            .unwrap_or_else(|_| b"{}".to_vec());
        let mut response = HttpResponse::new(body.into());
        *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        return Some(response);
    }
    None
}

#[cfg_attr(not(feature = "mcp"), allow(unused_variables))]
pub(crate) fn build_discovery_and_mcp_routes(
    handle: Weak<RwLock<RpcServer>>,
    disabled: Arc<HashSet<String>>,
    auth: Arc<Option<BasicAuth>>,
    node_version: &'static str,
    max_body_bytes: u64,
    rate_limiter: Option<Arc<GovernorRateLimiter>>,
    caps: crate::openapi::DiscoveryCapabilities,
) -> Router {
    let openapi_body = bytes::Bytes::from(
        serde_json::to_vec(&crate::openapi::openapi_spec_for(node_version, caps))
            .unwrap_or_else(|_| b"{}".to_vec()),
    );
    let openapi_auth = Arc::clone(&auth);
    let openapi_limiter = rate_limiter.clone();
    #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
    let mut router = Router::new().route(
        "/openapi.json",
        routing::get(move |req: Request| {
            let body = openapi_body.clone();
            let auth = Arc::clone(&openapi_auth);
            let limiter = openapi_limiter.clone();
            async move {
                if let Some(rejected) =
                    check_discovery_auth_and_rate_limit(&req, auth.as_ref(), limiter.as_deref())
                {
                    return rejected;
                }
                let mut resp = HttpResponse::new(axum::body::Body::from(body));
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                resp.headers_mut().insert(
                    axum::http::header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                resp.headers_mut().insert(
                    axum::http::header::CACHE_CONTROL,
                    HeaderValue::from_static("no-store"),
                );
                resp
            }
        }),
    );

    #[cfg(not(feature = "mcp"))]
    {
        router
    }

    #[cfg(feature = "mcp")]
    {
        if !caps.mcp {
            return router;
        }
        let llms_body =
            bytes::Bytes::from(crate::openapi::llms_txt_for(node_version, caps).into_bytes());
        let llms_auth = Arc::clone(&auth);
        let llms_limiter = rate_limiter.clone();
        router = router.route(
            "/llms.txt",
            routing::get(move |req: Request| {
                let body = llms_body.clone();
                let auth = Arc::clone(&llms_auth);
                let limiter = llms_limiter.clone();
                async move {
                    if let Some(rejected) =
                        check_discovery_auth_and_rate_limit(&req, auth.as_ref(), limiter.as_deref())
                    {
                        return rejected;
                    }
                    let mut resp = HttpResponse::new(axum::body::Body::from(body));
                    resp.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_static("text/plain; charset=utf-8"),
                    );
                    resp.headers_mut().insert(
                        axum::http::header::X_CONTENT_TYPE_OPTIONS,
                        HeaderValue::from_static("nosniff"),
                    );
                    resp.headers_mut().insert(
                        axum::http::header::CACHE_CONTROL,
                        HeaderValue::from_static("no-store"),
                    );
                    resp
                }
            }),
        );
        struct LiveMcpReader {
            system: Option<Arc<neo_system::NeoSystem>>,
            node_version: &'static str,
            handle: Weak<RwLock<RpcServer>>,
            disabled: Arc<HashSet<String>>,
            standard_admission: Option<(Arc<GovernorRateLimiter>, std::net::IpAddr)>,
        }
        impl LiveMcpReader {
            fn chain_error(err: RpcError) -> String {
                // Never format large error data into the MCP wire message. The
                // native RPC retains its original data and correlation details.
                const MAX_DETAIL_BYTES: usize = 4096;
                let code = err.code();
                match code {
                    -32603 => "-32603: Internal RPC error".to_string(),
                    -32001 => "-32001: Too many requests".to_string(),
                    _ if err
                        .message()
                        .len()
                        .saturating_add(err.data().map_or(0, str::len))
                        > MAX_DETAIL_BYTES =>
                    {
                        format!("{code}: RPC error details omitted")
                    }
                    _ => format!("{code}: {}", err.error_message()),
                }
            }

            fn call_rpc(&self, method: &str, params: &[Value]) -> Result<Value, RpcError> {
                use crate::middleware::RateLimitTier;
                let method_key = crate::rpc_helpers::rpc_method_key(method);
                if self.disabled.contains(method_key.as_ref()) {
                    return Err(RpcError::access_denied());
                }
                if let Some((limiter, ip)) = &self.standard_admission {
                    let tier = RateLimitTier::from_method(method);
                    if tier == RateLimitTier::Standard {
                        // A throttle may have started while the admitted call
                        // waited for a worker. Do not charge Standard twice.
                        if limiter.is_ip_throttled(ip) {
                            limiter.record_blocked_hit(*ip);
                            return Err(RpcError::too_many_requests());
                        }
                    } else if limiter.check_with_tier(*ip, tier).is_blocked() {
                        return Err(RpcError::too_many_requests());
                    }
                }
                let Some(srv) = self.handle.upgrade() else {
                    return Err(RpcError::internal_server_error());
                };
                let guard = srv
                    .try_read()
                    .ok_or_else(|| RpcError::new(-32000, "RPC server busy; retry", None))?;
                let _heavy_guard = if handlers::is_heavy_rpc_method(&method_key)
                    && !super::rpc_transport::heavy_permit_held()
                {
                    let limiter = guard.heavy_rpc_limiter();
                    Some(limiter.try_acquire().ok_or_else(|| {
                        RpcError::new(
                            -32000,
                            "Server busy: heavy RPC concurrency limit reached",
                            None,
                        )
                    })?)
                } else {
                    None
                };
                guard.dispatch_registered_call(method, params)
            }
        }
        impl crate::mcp::McpChainReader for LiveMcpReader {
            fn block_count(&self) -> u32 {
                self.system
                    .as_deref()
                    .and_then(|system| {
                        crate::rpc_server_blockchain::RpcServerBlockchain::block_count_val(system)
                            .ok()
                    })
                    .unwrap_or(0)
            }
            fn node_version(&self) -> &str {
                self.node_version
            }
            fn network_magic(&self) -> Option<u32> {
                self.system.as_ref().map(|system| system.settings().network)
            }
            fn mempool_counts(&self) -> Option<(usize, usize)> {
                self.system
                    .as_ref()?
                    .context()
                    .memory_pool_handle()
                    .try_lock()
                    .map(|pool| (pool.verified_count(), pool.unverified_count()))
            }
            fn peer_count(&self) -> Option<usize> {
                self.system
                    .as_ref()?
                    .context()
                    .local_node_service()
                    .ok()?
                    .map(|node| node.connected_peers_count())
            }
            fn state_heights(&self) -> Option<(Option<u32>, Option<u32>)> {
                self.system
                    .as_ref()?
                    .state_store_typed()
                    .ok()?
                    .map(|store| store.root_indices())
            }
            fn get_account_portfolio(&self, address_or_hash: &str) -> Result<Value, String> {
                match self.call_rpc("getnep17balances", &[json!(address_or_hash)]) {
                    Ok(tracked) => return Ok(tracked),
                    // Only fall back when TokensTracker is unavailable (-32601 MethodNotFound);
                    // never bypass disabled_methods, rate limiting, or server-busy rejections.
                    Err(err) if err.code() == RpcError::method_not_found().code() => {}
                    Err(err) => return Err(Self::chain_error(err)),
                }
                // Fallback when TokensTracker is disabled: read native NEO + GAS directly.
                // The worker already captured the system outside the server lock.
                // A missing native row is zero, but a decoding error is not evidence of zero.
                let system = self
                    .system
                    .as_ref()
                    .ok_or_else(|| "-32000: RPC server unavailable".to_string())?;
                let account = crate::mcp::parse_account_hash(
                    address_or_hash,
                    system.settings().address_version,
                )?;
                let cache = system
                    .try_read_snapshot()
                    .map_err(|_| "-32000: Account balances unavailable".to_string())?;
                let neo_bal = neo_execution::NeoToken::new()
                    .balance_of_snapshot(cache.data_cache(), &account)
                    .map_err(|_| "-32000: NEO balance unavailable".to_string())?;
                let gas_bal = neo_execution::GasToken::new()
                    .balance_of_i128_snapshot(cache.data_cache(), &account)
                    .ok_or_else(|| "-32000: GAS balance unavailable".to_string())?;
                drop(cache);
                Ok(json!({
                    "address": address_or_hash,
                    "trackerFallback": true,
                    "balance": [
                        {
                            "assethash": neo_execution::NeoToken::contract_hash().to_string(),
                            "symbol": "NEO",
                            "decimals": "0",
                            "amount": neo_bal.to_string(),
                        },
                        {
                            "assethash": neo_execution::GasToken::contract_hash().to_string(),
                            "symbol": "GAS",
                            "decimals": "8",
                            "amount": gas_bal.to_string(),
                        }
                    ]
                }))
            }
            fn get_contract_manifest(&self, contract: &str) -> Result<Value, String> {
                self.call_rpc("getcontractstate", &[json!(contract)])
                    .map_err(Self::chain_error)
            }
            fn get_application_log(&self, tx_hash: &str) -> Result<Value, String> {
                self.call_rpc("getapplicationlog", &[json!(tx_hash)])
                    .map_err(Self::chain_error)
            }
            fn simulate_transaction(
                &self,
                script_b64: &str,
                max_fee_datoshi: Option<i64>,
            ) -> Result<Value, String> {
                use crate::middleware::RateLimitTier;
                let mut params = vec![json!(script_b64), Value::Null];
                if let Some(limit) = max_fee_datoshi {
                    params.push(json!({ "maxFeeDatoshi": limit }));
                }
                let method = "experimental_agentsimulatetransaction";
                let method_key = crate::rpc_helpers::rpc_method_key(method);
                if self.disabled.contains(method_key.as_ref()) {
                    return Err(Self::chain_error(RpcError::access_denied()));
                }
                if let Some((limiter, ip)) = &self.standard_admission
                    && limiter
                        .check_with_tier(*ip, RateLimitTier::from_method(method))
                        .is_blocked()
                {
                    return Err(Self::chain_error(RpcError::too_many_requests()));
                }
                let Some(srv) = self.handle.upgrade() else {
                    return Err(Self::chain_error(RpcError::internal_server_error()));
                };
                let guard = srv.try_read().ok_or_else(|| {
                    Self::chain_error(RpcError::new(-32000, "RPC server busy; retry", None))
                })?;
                if !guard.is_method_registered(&method_key) {
                    return Err(Self::chain_error(
                        RpcError::method_not_found().with_data(method.to_string()),
                    ));
                }
                let _heavy_guard = if handlers::is_heavy_rpc_method(&method_key)
                    && !super::rpc_transport::heavy_permit_held()
                {
                    Some(guard.heavy_rpc_limiter().try_acquire().ok_or_else(|| {
                        Self::chain_error(RpcError::new(
                            -32000,
                            "Server busy: heavy RPC concurrency limit reached",
                            None,
                        ))
                    })?)
                } else {
                    None
                };
                crate::smart_contract::invocation::agent_simulate_transaction_preview(
                    &guard, &params,
                )
                .map_err(Self::chain_error)
            }
        }

        let mcp_limit = max_body_bytes.min(1024 * 1024);

        router.route(
            "/mcp",
            routing::post(move |req: Request| {
                let auth = Arc::clone(&auth);
                let handle = handle.clone();
                let disabled = Arc::clone(&disabled);
                let rate_limiter = rate_limiter.clone();
                async move {
                    let remote = req.extensions().get::<SocketAddr>().copied();
                    let agent_capability = req
                        .headers()
                        .get(crate::mcp::MCP_CAPABILITY_HEADER)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    if let Some(rejected) = check_discovery_auth_and_rate_limit(
                        &req,
                        auth.as_ref(),
                        rate_limiter.as_deref(),
                    ) {
                        return rejected;
                    }
                    if req.headers().contains_key(TRANSFER_ENCODING) {
                        return StatusCode::LENGTH_REQUIRED.into_response();
                    }
                    let Some(declared) = req
                        .headers()
                        .get(CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok())
                    else {
                        return StatusCode::LENGTH_REQUIRED.into_response();
                    };
                    if declared > mcp_limit {
                        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                    }
                    let Ok(body) = axum::body::to_bytes(req.into_body(), mcp_limit as usize).await
                    else {
                        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                    };
                    let parsed = serde_json::from_slice::<crate::mcp::McpRequest>(&body);
                    let response_json = match parsed {
                        Ok(req) => {
                            // Transport acknowledgements require no node handle, worker
                            // or heavy permit. Notifications never trigger an operation.
                            if req.is_http_notification() {
                                return StatusCode::ACCEPTED.into_response();
                            }
                            if let Some(reply) = req.ping_response() {
                                return axum::Json(reply).into_response();
                            }
                            // The SRE resource reads the same potentially large status
                            // as neo_ai_self_heal_status. Discovery and cached resources
                            // do not need this permit.
                            let sre_status = req.method == "resources/read"
                                && req.params["uri"] == crate::mcp::SRE_STATUS_URI;
                            let heavy_permit = if req.method == "tools/call" || sre_status {
                                if let Some(srv) = handle.upgrade() {
                                    let Some(limiter) = srv.try_read().map(|g| g.heavy_rpc_limiter()) else {
                                        return axum::Json(error_response(
                                            req.id.clone(),
                                            RpcError::new(-32000, "RPC server busy; retry", None),
                                        )).into_response();
                                    };
                                    match limiter
                                        .acquire_timeout(
                                            super::rpc_transport::HEAVY_RPC_WAIT_TIMEOUT,
                                        )
                                        .await
                                    {
                                        Some(permit) => Some(permit),
                                        None => {
                                            let err_body = error_response(
                                                req.id.clone(),
                                                RpcError::new(
                                                    -32000,
                                                    "Server busy: heavy RPC concurrency limit reached",
                                                    None,
                                                ),
                                            );
                                            let bytes = serde_json::to_vec(&err_body)
                                                .unwrap_or_else(|_| b"{}".to_vec());
                                            let mut resp = HttpResponse::new(bytes.into());
                                            resp.headers_mut().insert(
                                                CONTENT_TYPE,
                                                HeaderValue::from_static("application/json"),
                                            );
                                            return resp;
                                        }
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let client_key = crate::client_identity::current_client_key();
                            let blocking_handle = handle.clone();
                            let blocking_disabled = Arc::clone(&disabled);
                            // This exact limiter and peer passed the Standard
                            // admission check before the request body was read.
                            let standard_admission = rate_limiter.zip(remote.map(|addr| addr.ip()));
                            run_blocking_job(req.is_cancellable_read(), move || {
                                let _client_key_guard =
                                    crate::client_identity::enter_blocking_client_key(client_key);
                                let _heavy_scope = heavy_permit
                                    .as_ref()
                                    .map(|_| super::rpc_transport::enter_heavy_permit_held());
                                // Copy handles under the server lock. Only the requested tool
                                // reads node state, after the guard has been dropped.
                                let (system, ai_bridge, defender_authorized) =
                                    match blocking_handle.upgrade() {
                                        Some(srv) => match srv.try_read() {
                                            Some(g) => (
                                                Some(g.system()),
                                                g.mcp_ai_bridge(),
                                                g.verify_mcp_capability_token(
                                                    agent_capability.as_deref(),
                                                ),
                                            ),
                                            None => {
                                                return serde_json::to_vec(&error_response(
                                                    None,
                                                    RpcError::internal_server_error()
                                                        .with_data("RPC server busy; retry"),
                                                ))
                                                .unwrap_or_else(|_| b"{}".to_vec());
                                            }
                                        },
                                        None => (None, None, false),
                                    };
                                let reader = LiveMcpReader {
                                    system,
                                    node_version,
                                    handle: blocking_handle,
                                    disabled: blocking_disabled,
                                    standard_admission,
                                };
                                let mcp_resp = crate::mcp::handle_mcp_request_with_ai(
                                    &req,
                                    &reader,
                                    ai_bridge.as_deref(),
                                    defender_authorized,
                                );
                                serde_json::to_vec(&mcp_resp).unwrap_or_else(|_| b"{}".to_vec())
                            })
                            .await
                            .unwrap_or_else(|err| {
                                tracing::error!(target: "neo::rpc", error = %err, "MCP worker task failed");
                                serde_json::to_vec(&error_response(
                                    None,
                                    RpcError::internal_server_error(),
                                ))
                                .unwrap_or_else(|_| b"{}".to_vec())
                            })
                        }
                        Err(err) => {
                            let err_body = json!({
                                "jsonrpc": "2.0",
                                "id": Value::Null,
                                "error": { "code": -32700, "message": format!("parse error: {err}") }
                            });
                            serde_json::to_vec(&err_body).unwrap_or_else(|_| b"{}".to_vec())
                        }
                    };
                    let mut resp = HttpResponse::new(response_json.into());
                    resp.headers_mut()
                        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    resp
                }
            }),
        )
    }
}

/// A queued read owns only a weak reference, so disconnect drops the payload
/// and permit. Once started the job owns both until it returns. Writes, plugins
/// and notifications keep Tokio's normal detached-on-drop behavior.
async fn run_blocking_job<T: Default + Send + 'static>(
    cancel_queued: bool,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    if !cancel_queued {
        return tokio::task::spawn_blocking(job).await;
    }
    let pending = Arc::new(parking_lot::Mutex::new(Some(job)));
    let worker = Arc::downgrade(&pending);
    let result = tokio::task::spawn_blocking(move || {
        let job = worker.upgrade().and_then(|slot| slot.lock().take());
        job.map_or_else(T::default, |run| run())
    })
    .await;
    drop(pending);
    result
}

pub(crate) fn build_ws_route(
    bridge: std::sync::Arc<super::ws::WsEventBridge>,
    subscription_mgr: std::sync::Arc<super::ws::SubscriptionManager>,
    auth: Arc<Option<BasicAuth>>,
    ws_limiter: super::rpc_transport::WsConnectionLimiter,
    tls_enabled: bool,
) -> Router {
    Router::new().route(
        "/ws",
        routing::get(move |req: Request| {
            let bridge = Arc::clone(&bridge);
            let subscription_mgr = Arc::clone(&subscription_mgr);
            let auth = Arc::clone(&auth);
            let ws_limiter = ws_limiter.clone();
            async move {
                let (mut parts, _body) = req.into_parts();
                let authorization = parts
                    .headers
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok());
                // A07: WebSocket upgrades must honor the same BasicAuth gate as HTTP RPC.
                if let Some(credentials) = auth.as_ref()
                    && !cors::verify_basic_auth(authorization, credentials)
                {
                    let mut response = HttpResponse::new(Vec::new().into());
                    *response.status_mut() = StatusCode::UNAUTHORIZED;
                    response.headers_mut().insert(
                        WWW_AUTHENTICATE,
                        HeaderValue::from_static("Basic realm=\"neo-rpc\""),
                    );
                    return response;
                }

                // Block Cross-Site WebSocket Hijacking (CSWSH): if a browser sends
                // an Origin header, its scheme must be http(s) and its host and
                // effective port must exactly match the Host header.
                if let Some(origin_hdr) = parts.headers.get(ORIGIN) {
                    let same_origin = origin_hdr
                        .to_str()
                        .ok()
                        .and_then(|val| url::Url::parse(val).ok())
                        .filter(|u| {
                            if tls_enabled {
                                u.scheme() == "https"
                            } else {
                                matches!(u.scheme(), "http" | "https")
                            }
                        })
                        .and_then(|origin_url| {
                            let orig_host = origin_url.host_str()?;
                            let orig_port = origin_url.port_or_known_default()?;
                            let host_hdr = parts
                                .headers
                                .get(axum::http::header::HOST)
                                .and_then(|v| v.to_str().ok())?;
                            let scheme = if tls_enabled {
                                "https"
                            } else {
                                origin_url.scheme()
                            };
                            let host_url =
                                url::Url::parse(&format!("{scheme}://{host_hdr}")).ok()?;
                            if !host_url.username().is_empty()
                                || host_url.password().is_some()
                                || host_url.path() != "/"
                                || host_url.query().is_some()
                                || host_url.fragment().is_some()
                            {
                                return None;
                            }
                            let req_host = host_url.host_str()?;
                            let req_port = host_url.port_or_known_default()?;
                            Some(orig_host.eq_ignore_ascii_case(req_host) && orig_port == req_port)
                        })
                        .unwrap_or(false);
                    if !same_origin {
                        let mut response = HttpResponse::new(Vec::new().into());
                        *response.status_mut() = StatusCode::FORBIDDEN;
                        return response;
                    }
                }

                let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                    Ok(ws) => ws,
                    Err(rejection) => return rejection.into_response(),
                };
                let remote_ip = parts.extensions.get::<SocketAddr>().map_or(
                    std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                    SocketAddr::ip,
                );
                let Some(ws_guard) = ws_limiter.try_acquire(remote_ip) else {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                };
                // Free the HTTP short-request connection slot once we have a
                // dedicated WebSocket permit so idle WS clients cannot starve HTTP RPC.
                if let Some(permit) = parts
                    .extensions
                    .get::<super::rpc_transport::ConnectionPermit>()
                {
                    permit.release();
                }
                let event_rx = bridge.subscribe_cached_sequenced();
                let replay_bridge = Arc::clone(&bridge);
                let mgr = subscription_mgr.clone();
                ws.max_frame_size(64 * 1024)
                    .max_message_size(64 * 1024)
                    .on_upgrade(move |socket| async move {
                        let _ws_guard = ws_guard;
                        super::ws::ws_handler_cached_sequenced(
                            socket,
                            event_rx,
                            mgr,
                            replay_bridge,
                        )
                        .await;
                    })
                    .into_response()
            }
        }),
    )
}

/// Largest POST body accepted, in bytes. The gate receives the body and the
/// POST route checks its declared length; both must use the same limit.
pub(crate) fn max_post_body_len(settings: &RpcServerConfig) -> u64 {
    (settings.max_request_body_size as u64).max(1)
}

pub(crate) fn success_response(id: Option<Value>, result: Value) -> Value {
    let mut response = Map::new();
    response.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    response.insert("result".to_string(), result);
    response.insert("id".to_string(), id.unwrap_or(Value::Null));
    Value::Object(response)
}

pub(crate) fn error_response(id: Option<Value>, error: RpcError) -> Value {
    let mut response = Map::new();
    response.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    response.insert("id".to_string(), id.unwrap_or(Value::Null));

    let mut error_obj = Map::new();
    error_obj.insert("code".to_string(), json!(error.code()));
    error_obj.insert("message".to_string(), Value::String(error.error_message()));
    if let Some(data) = error.data() {
        error_obj.insert("data".to_string(), Value::String(data.to_string()));
    }

    response.insert("error".to_string(), Value::Object(error_obj));
    Value::Object(response)
}

/// Pre-serialized or DOM JSON-RPC response body.
pub(super) enum RpcResponseBody {
    Value(Value),
    Raw(Vec<u8>),
}

impl RpcResponseBody {
    pub(super) fn into_json_bytes(self) -> Vec<u8> {
        match self {
            Self::Raw(bytes) => bytes,
            Self::Value(value) => serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
        }
    }

    pub(super) fn write_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Raw(bytes) => out.extend_from_slice(bytes),
            Self::Value(value) => {
                if serde_json::to_writer(&mut *out, value).is_err() {
                    out.extend_from_slice(b"{}");
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn into_value(self) -> Value {
        match self {
            Self::Value(value) => value,
            Self::Raw(bytes) => serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        }
    }
}

pub(crate) fn success_raw_response(id: Option<&Value>, result_json: &[u8]) -> RpcResponseBody {
    let mut out = Vec::with_capacity(result_json.len().saturating_add(48));
    out.extend_from_slice(br#"{"jsonrpc":"2.0","result":"#);
    out.extend_from_slice(result_json);
    out.extend_from_slice(br#","id":"#);
    match id {
        Some(id_val) => {
            if serde_json::to_writer(&mut out, id_val).is_err() {
                out.extend_from_slice(b"null");
            }
        }
        None => out.extend_from_slice(b"null"),
    }
    out.push(b'}');
    RpcResponseBody::Raw(out)
}

pub(super) fn build_http_response(
    body: Option<Value>,
    unauthorized: bool,
    challenge: bool,
) -> HttpResponse {
    build_http_response_body(body.map(RpcResponseBody::Value), unauthorized, challenge)
}

pub(super) fn build_http_response_body(
    body: Option<RpcResponseBody>,
    unauthorized: bool,
    challenge: bool,
) -> HttpResponse {
    let (mut response, _has_body) = if let Some(body) = body {
        let json = body.into_json_bytes();
        let mut response = HttpResponse::new(json.into());
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        (response, true)
    } else {
        (HttpResponse::new(Vec::new().into()), false)
    };

    *response.status_mut() = if unauthorized {
        StatusCode::UNAUTHORIZED
    } else {
        StatusCode::OK
    };

    response.headers_mut().insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );

    if challenge {
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"Restricted\""),
        );
    }

    response
}

pub(super) struct RequestOutcome {
    pub(super) response: Option<RpcResponseBody>,
    pub(super) unauthorized: bool,
}

pub(super) fn exceeds_max_depth(value: &Value, max_depth: usize) -> bool {
    fn walk(value: &Value, depth: usize, max_depth: usize) -> bool {
        if depth > max_depth {
            return true;
        }
        match value {
            Value::Array(values) => values.iter().any(|value| walk(value, depth + 1, max_depth)),
            Value::Object(map) => map.values().any(|value| walk(value, depth + 1, max_depth)),
            _ => false,
        }
    }

    walk(value, 1, max_depth)
}

/// [`exceeds_max_depth`] for JSON text that has not been parsed yet.
///
impl RequestOutcome {
    pub(super) const fn response_body(body: RpcResponseBody) -> Self {
        Self {
            response: Some(body),
            unauthorized: false,
        }
    }

    pub(super) const fn response(value: Value) -> Self {
        Self {
            response: Some(RpcResponseBody::Value(value)),
            unauthorized: false,
        }
    }

    pub(super) const fn error(value: Value, unauthorized: bool) -> Self {
        Self {
            response: Some(RpcResponseBody::Value(value)),
            unauthorized,
        }
    }

    pub(super) fn without_response(mut self) -> Self {
        self.response = None;
        self
    }
}
