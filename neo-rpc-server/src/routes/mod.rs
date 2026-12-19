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
#[cfg(test)]
mod tests;

pub(crate) use cors::BasicAuth;
use cors::{CorsConfig, apply_cors};
pub(crate) use gate::HttpGate;
use handlers::handle_post_request;
#[cfg(feature = "jsonrpsee-server")]
pub(crate) use handlers::{invoke_rpc_handler, resolve_rpc_handler};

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

    attach_rest_v1_routes(router, rest_filters)
}

async fn dispatch_rest_rpc(
    filters: RpcFilters,
    req: Request,
    method: &'static str,
    params: Value,
) -> HttpResponse {
    let remote = req.extensions().get::<SocketAddr>().copied();
    let origin = req.headers().get(ORIGIN).cloned();
    let authorization = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let payload = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))
    .unwrap_or_default();
    handle_post_request(
        filters,
        remote,
        origin,
        authorization,
        bytes::Bytes::from(payload),
    )
    .await
}

fn attach_rest_v1_routes(router: Router, filters: RpcFilters) -> Router {
    let f_height = filters.clone();
    let f_version = filters.clone();
    let f_state = filters.clone();
    let f_mempool = filters.clone();
    let f_peers = filters.clone();
    let f_committee = filters.clone();
    let f_validators = filters.clone();
    let f_contract = filters.clone();
    let f_block = filters.clone();
    let f_tx = filters.clone();
    let f_log = filters;

    router
        .route(
            "/api/v1/height",
            routing::get(move |req: Request| {
                let f = f_height.clone();
                async move { dispatch_rest_rpc(f, req, "getblockcount", json!([])).await }
            }),
        )
        .route(
            "/api/v1/version",
            routing::get(move |req: Request| {
                let f = f_version.clone();
                async move { dispatch_rest_rpc(f, req, "getversion", json!([])).await }
            }),
        )
        .route(
            "/api/v1/stateheight",
            routing::get(move |req: Request| {
                let f = f_state.clone();
                async move { dispatch_rest_rpc(f, req, "getstateheight", json!([])).await }
            }),
        )
        .route(
            "/api/v1/mempool",
            routing::get(move |req: Request| {
                let f = f_mempool.clone();
                async move { dispatch_rest_rpc(f, req, "getrawmempool", json!([])).await }
            }),
        )
        .route(
            "/api/v1/peers",
            routing::get(move |req: Request| {
                let f = f_peers.clone();
                async move { dispatch_rest_rpc(f, req, "getconnectioncount", json!([])).await }
            }),
        )
        .route(
            "/api/v1/committee",
            routing::get(move |req: Request| {
                let f = f_committee.clone();
                async move { dispatch_rest_rpc(f, req, "getcommittee", json!([])).await }
            }),
        )
        .route(
            "/api/v1/validators",
            routing::get(move |req: Request| {
                let f = f_validators.clone();
                async move { dispatch_rest_rpc(f, req, "getnextblockvalidators", json!([])).await }
            }),
        )
        .route(
            "/api/v1/contracts/{hash}",
            routing::get(move |axum::extract::Path(hash): axum::extract::Path<String>, req: Request| {
                let f = f_contract.clone();
                async move { dispatch_rest_rpc(f, req, "getcontractstate", json!([hash])).await }
            }),
        )
        .route(
            "/api/v1/blocks/{id}",
            routing::get(move |axum::extract::Path(id): axum::extract::Path<String>, req: Request| {
                let f = f_block.clone();
                async move {
                    let block_id = id
                        .parse::<u32>()
                        .map_or_else(|_| Value::String(id), |h| json!(h));
                    dispatch_rest_rpc(f, req, "getblock", json!([block_id, 1])).await
                }
            }),
        )
        .route(
            "/api/v1/transactions/{hash}",
            routing::get(move |axum::extract::Path(hash): axum::extract::Path<String>, req: Request| {
                let f = f_tx.clone();
                async move { dispatch_rest_rpc(f, req, "getrawtransaction", json!([hash, 1])).await }
            }),
        )
        .route(
            "/api/v1/applicationlog/{hash}",
            routing::get(move |axum::extract::Path(hash): axum::extract::Path<String>, req: Request| {
                let f = f_log.clone();
                async move { dispatch_rest_rpc(f, req, "getapplicationlog", json!([hash])).await }
            }),
        )
}

pub(crate) fn build_discovery_and_mcp_routes(
    handle: Weak<RwLock<RpcServer>>,
    auth: Arc<Option<BasicAuth>>,
    node_version: &'static str,
    max_body_bytes: u64,
    rate_limiter: Option<Arc<GovernorRateLimiter>>,
) -> Router {
    struct LiveMcpReader {
        block_count: u32,
        node_version: &'static str,
        mempool_counts: Option<(usize, usize)>,
        peer_count: Option<usize>,
        state_heights: Option<(Option<u32>, Option<u32>)>,
        handle: Weak<RwLock<RpcServer>>,
    }
    impl LiveMcpReader {
        fn call_rpc(&self, method: &str, params: &[Value]) -> Result<Value, String> {
            let Some(srv) = self.handle.upgrade() else {
                return Err("RPC server unavailable".to_string());
            };
            let guard = srv
                .try_read()
                .ok_or_else(|| "RPC server busy; retry".to_string())?;
            let resp = guard.dispatch_jsonrpc_call(Some(json!(1)), method, params);
            if let Some(err) = resp.get("error") {
                return Err(err.to_string());
            }
            resp.get("result")
                .cloned()
                .ok_or_else(|| format!("RPC method '{method}' returned empty result"))
        }
    }
    impl crate::mcp::McpChainReader for LiveMcpReader {
        fn block_count(&self) -> u32 {
            self.block_count
        }
        fn node_version(&self) -> &str {
            self.node_version
        }
        fn mempool_counts(&self) -> Option<(usize, usize)> {
            self.mempool_counts
        }
        fn peer_count(&self) -> Option<usize> {
            self.peer_count
        }
        fn state_heights(&self) -> Option<(Option<u32>, Option<u32>)> {
            self.state_heights
        }
        fn get_account_portfolio(&self, address_or_hash: &str) -> Result<Value, String> {
            if let Ok(tracked) = self.call_rpc("getnep17balances", &[json!(address_or_hash)]) {
                return Ok(tracked);
            }
            // Fallback when TokensTracker is disabled: read native NEO + GAS directly.
            let Some(srv) = self.handle.upgrade() else {
                return Err("RPC server unavailable".to_string());
            };
            let guard = srv
                .try_read()
                .ok_or_else(|| "RPC server busy; retry".to_string())?;
            let addr_ver = guard.system().settings().address_version;
            let account = crate::mcp::parse_account_hash(address_or_hash, addr_ver)?;
            let cache = guard.system().store_cache();
            let neo_bal = neo_execution::NeoToken::new()
                .balance_of_snapshot(cache.data_cache(), &account)
                .unwrap_or_default();
            let gas_bal = neo_execution::GasToken::new()
                .balance_of_i128_snapshot(cache.data_cache(), &account)
                .unwrap_or(0);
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
        }
        fn get_application_log(&self, tx_hash: &str) -> Result<Value, String> {
            self.call_rpc("getapplicationlog", &[json!(tx_hash)])
        }
        fn simulate_transaction(
            &self,
            script_b64: &str,
            max_fee_datoshi: Option<i64>,
        ) -> Result<Value, String> {
            let mut params = vec![json!(script_b64), json!([])];
            if let Some(limit) = max_fee_datoshi {
                params.push(json!(limit));
            }
            self.call_rpc("experimental_agentsimulatetransaction", &params)
        }
    }

    let mcp_limit = max_body_bytes.min(1024 * 1024);

    Router::new()
        .route(
            "/openapi.json",
            routing::get(move || async move {
                let body = serde_json::to_vec(&crate::openapi::openapi_spec(node_version))
                    .unwrap_or_else(|_| b"{}".to_vec());
                let mut resp = HttpResponse::new(axum::body::Body::from(body));
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                resp
            }),
        )
        .route(
            "/llms.txt",
            routing::get(move || async move {
                let body = crate::openapi::llms_txt(node_version).into_bytes();
                let mut resp = HttpResponse::new(axum::body::Body::from(body));
                resp.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                resp
            }),
        )
        .route(
            "/mcp",
            routing::post(move |req: Request| {
                let auth = Arc::clone(&auth);
                let handle = handle.clone();
                let rate_limiter = rate_limiter.clone();
                async move {
                    let remote = req.extensions().get::<SocketAddr>().copied();
                    let authorization = req
                        .headers()
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    if let Some(credentials) = auth.as_ref()
                        && !cors::verify_basic_auth(authorization.as_deref(), credentials)
                    {
                        let mut response = HttpResponse::new(Vec::new().into());
                        *response.status_mut() = StatusCode::UNAUTHORIZED;
                        response.headers_mut().insert(
                            WWW_AUTHENTICATE,
                            HeaderValue::from_static("Basic realm=\"neo-rpc\""),
                        );
                        return response;
                    }
                    if let (Some(limiter), Some(addr)) = (rate_limiter.as_ref(), remote)
                        && limiter.check(addr.ip()).is_blocked()
                    {
                        let body = serde_json::to_vec(&error_response(
                            None,
                            RpcError::too_many_requests(),
                        ))
                        .unwrap_or_else(|_| b"{}".to_vec());
                        let mut response = HttpResponse::new(body.into());
                        *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
                        response
                            .headers_mut()
                            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                        return response;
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
                            let (block_count, mempool_counts, peer_count, state_heights) = handle
                                .upgrade()
                                .and_then(|srv| {
                                    srv.try_read().map(|g| {
                                        let system = g.system();
                                        let block_count =
                                            system.current_block_index().saturating_add(1);
                                        let mempool_counts = system
                                            .context()
                                            .memory_pool_handle()
                                            .try_lock()
                                            .map(|pool| {
                                                (pool.verified_count(), pool.unverified_count())
                                            });
                                        let peer_count = system
                                            .context()
                                            .local_node_service()
                                            .ok()
                                            .flatten()
                                            .map(|node| node.connected_peers_count());
                                        let state_heights = system
                                            .state_store_typed()
                                            .ok()
                                            .flatten()
                                            .map(|s| {
                                                (
                                                    s.local_root_index_opt(),
                                                    s.validated_root_index_opt(),
                                                )
                                            });
                                        (block_count, mempool_counts, peer_count, state_heights)
                                    })
                                })
                                .unwrap_or((0, None, None, None));
                            let reader = LiveMcpReader {
                                block_count,
                                node_version,
                                mempool_counts,
                                peer_count,
                                state_heights,
                                handle: handle.clone(),
                            };
                            let mcp_resp = crate::mcp::handle_mcp_request(&req, &reader);
                            serde_json::to_vec(&mcp_resp).unwrap_or_else(|_| b"{}".to_vec())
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

pub(crate) fn build_ws_route(
    bridge: std::sync::Arc<super::ws::WsEventBridge>,
    subscription_mgr: std::sync::Arc<super::ws::SubscriptionManager>,
    auth: Arc<Option<BasicAuth>>,
) -> Router {
    Router::new().route(
        "/ws",
        routing::get(move |req: Request| {
            let bridge = Arc::clone(&bridge);
            let subscription_mgr = Arc::clone(&subscription_mgr);
            let auth = Arc::clone(&auth);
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

                let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                    Ok(ws) => ws,
                    Err(rejection) => return rejection.into_response(),
                };
                let event_rx = bridge.subscribe();
                let replay_bridge = Arc::clone(&bridge);
                let mgr = subscription_mgr.clone();
                ws.max_frame_size(64 * 1024)
                    .max_message_size(64 * 1024)
                    .on_upgrade(move |socket| {
                        super::ws::ws_handler_with_replay(
                            socket,
                            event_rx,
                            mgr,
                            Some(replay_bridge),
                        )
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
/// `enclosing` is the number of arrays and objects the text sits inside, so
/// that a fragment is measured as part of its document. The text is walked
/// once, without recursion and without building a value, which makes this
/// safe to run on input of any depth before a parser sees it.
///
/// The verdict is the one [`exceeds_max_depth`] gives for the parsed
/// document. The only exception is a repeated object key: parsing keeps the
/// last value, this counts them all, so it can only be the stricter of the two.
#[cfg(feature = "jsonrpsee-server")]
fn text_exceeds_max_depth(text: &[u8], enclosing: usize, max_depth: usize) -> bool {
    let mut open = enclosing;
    let mut in_string = false;
    let mut escaped = false;
    for &byte in text {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' | b',' | b':' => {}
            b']' | b'}' => open = open.saturating_sub(1),
            // Anything else belongs to a value (or to a key, which has one)
            // lying one level below the containers open around it.
            _ => {
                if open >= max_depth {
                    return true;
                }
                match byte {
                    b'[' | b'{' => open += 1,
                    b'"' => in_string = true,
                    _ => {}
                }
            }
        }
    }
    false
}

/// Whether a request carrying these `params`, given as unparsed JSON text,
/// is one the routes here refuse for its depth.
///
/// The limit applies to the whole body, so `params` are measured where they
/// lie in it: inside the request object and, for a request sent in a batch,
/// inside the batch array as well.
#[cfg(feature = "jsonrpsee-server")]
pub(crate) fn params_exceed_max_depth(params: &str, batched: bool) -> bool {
    let enclosing = if batched { 2 } else { 1 };
    text_exceeds_max_depth(params.as_bytes(), enclosing, MAX_PARAMS_DEPTH)
}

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
