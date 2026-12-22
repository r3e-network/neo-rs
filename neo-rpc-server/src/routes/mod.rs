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
use handlers::{dispatch_direct_rpc_call, handle_post_request};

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

    let livez_server = rest_filters.server.clone();
    let livez_auth = Arc::clone(&rest_filters.auth);
    let livez_limiter = rest_filters.rate_limiter.clone();
    let readyz_server = rest_filters.server.clone();
    let readyz_auth = Arc::clone(&rest_filters.auth);
    let readyz_limiter = rest_filters.rate_limiter.clone();
    attach_rest_v1_routes(router, rest_filters)
        .route(
            "/livez",
            routing::get(move |req: Request| {
                let server = livez_server.clone();
                let auth = Arc::clone(&livez_auth);
                let limiter = livez_limiter.clone();
                async move {
                    if let Some(rejected) =
                        check_discovery_auth_and_rate_limit(&req, auth.as_ref(), limiter.as_deref())
                    {
                        return rejected;
                    }
                    if let Some(rejected) =
                        check_discovery_auth_and_rate_limit(&req, auth.as_ref(), limiter.as_deref())
                    {
                        return rejected;
                    }
                    let poisoned = server
                        .upgrade()
                        .is_some_and(|s| s.read().system().is_persistence_poisoned());
                    let status = if poisoned {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::OK
                    };
                    let body = if poisoned {
                        r#"{"live":false,"reason":"persistence_poisoned"}"#
                    } else {
                        r#"{"live":true}"#
                    };
                    let mut resp = HttpResponse::new(axum::body::Body::from(body));
                    *resp.status_mut() = status;
                    resp.headers_mut()
                        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    resp
                }
            }),
        )
        .route(
            "/readyz",
            routing::get(move |req: Request| {
                let server = readyz_server.clone();
                let auth = Arc::clone(&readyz_auth);
                let limiter = readyz_limiter.clone();
                async move {
                    if let Some(rejected) =
                        check_discovery_auth_and_rate_limit(&req, auth.as_ref(), limiter.as_deref())
                    {
                        return rejected;
                    }
                    if let Some(rejected) =
                        check_discovery_auth_and_rate_limit(&req, auth.as_ref(), limiter.as_deref())
                    {
                        return rejected;
                    }
                    let poisoned = server
                        .upgrade()
                        .is_some_and(|s| s.read().system().is_persistence_poisoned());
                    let status = if poisoned {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::OK
                    };
                    let body = if poisoned {
                        r#"{"ready":false,"reason":"persistence_poisoned"}"#
                    } else {
                        r#"{"ready":true}"#
                    };
                    let mut resp = HttpResponse::new(axum::body::Body::from(body));
                    *resp.status_mut() = status;
                    resp.headers_mut()
                        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    resp
                }
            }),
        )
        .layer(axum::middleware::from_fn(request_id_middleware))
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
    let req_id = resolve_request_id(req.headers());
    let span = tracing::debug_span!("rpc_http", request_id = %req_id, method = %req.method(), path = %req.uri().path());
    let _enter = span.enter();
    let mut resp = next.run(req).await;
    if let Ok(value) = HeaderValue::from_str(&req_id) {
        resp.headers_mut().insert("x-request-id", value);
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
            block_count: u32,
            node_version: &'static str,
            mempool_counts: Option<(usize, usize)>,
            peer_count: Option<usize>,
            state_heights: Option<(Option<u32>, Option<u32>)>,
            handle: Weak<RwLock<RpcServer>>,
            disabled: Arc<HashSet<String>>,
            rate_limiter: Option<Arc<GovernorRateLimiter>>,
            client_ip: Option<std::net::IpAddr>,
        }
        impl LiveMcpReader {
            fn call_rpc(&self, method: &str, params: &[Value]) -> Result<Value, RpcError> {
                let method_key = method.to_ascii_lowercase();
                if self.disabled.contains(&method_key) {
                    return Err(RpcError::access_denied());
                }
                if let (Some(limiter), Some(ip)) = (self.rate_limiter.as_ref(), self.client_ip)
                    && limiter.check_for_method(ip, method).is_blocked()
                {
                    return Err(RpcError::too_many_requests());
                }
                let Some(srv) = self.handle.upgrade() else {
                    return Err(RpcError::internal_server_error());
                };
                let _heavy_guard = if handlers::is_heavy_rpc_method(&method_key)
                    && !super::rpc_transport::heavy_permit_held()
                {
                    let limiter = srv.read().heavy_rpc_limiter();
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
                let guard = srv
                    .try_read()
                    .ok_or_else(|| RpcError::new(-32000, "RPC server busy; retry", None))?;
                let resp = guard.dispatch_jsonrpc_call(Some(json!(1)), method, params);
                if let Some(err) = resp.get("error") {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603) as i32;
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("RPC error")
                        .to_string();
                    let data = err.get("data").and_then(Value::as_str).map(str::to_owned);
                    return Err(RpcError::new(code, message, data));
                }
                resp.get("result")
                    .cloned()
                    .ok_or_else(RpcError::internal_server_error)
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
                match self.call_rpc("getnep17balances", &[json!(address_or_hash)]) {
                    Ok(tracked) => return Ok(tracked),
                    // Only fall back when TokensTracker is unavailable (-32601 MethodNotFound);
                    // never bypass disabled_methods, rate limiting, or server-busy rejections.
                    Err(err) if err.code() == RpcError::method_not_found().code() => {}
                    Err(err) => return Err(format!("{}: {}", err.code(), err.error_message())),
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
                    .map_err(|err| format!("{}: {}", err.code(), err.error_message()))
            }
            fn get_application_log(&self, tx_hash: &str) -> Result<Value, String> {
                self.call_rpc("getapplicationlog", &[json!(tx_hash)])
                    .map_err(|err| format!("{}: {}", err.code(), err.error_message()))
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
                    .map_err(|err| format!("{}: {}", err.code(), err.error_message()))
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
                            let heavy_permit = if req.method == "tools/call" {
                                if let Some(srv) = handle.upgrade() {
                                    let limiter = srv.read().heavy_rpc_limiter();
                                    drop(srv);
                                    match limiter
                                        .acquire_timeout(
                                            super::rpc_transport::HEAVY_RPC_WAIT_TIMEOUT,
                                        )
                                        .await
                                    {
                                        Some(permit) => Some(permit),
                                        None => {
                                            let err_body = error_response(
                                                None,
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
                            let blocking_limiter = rate_limiter.clone();
                            let client_ip = remote.as_ref().map(SocketAddr::ip);
                            tokio::task::spawn_blocking(move || {
                                let _client_key_guard =
                                    crate::client_identity::enter_blocking_client_key(client_key);
                                let _heavy_scope = heavy_permit
                                    .as_ref()
                                    .map(|_| super::rpc_transport::enter_heavy_permit_held());
                                let (
                                    block_count,
                                    mempool_counts,
                                    peer_count,
                                    state_heights,
                                    ai_bridge,
                                    defender_authorized,
                                ) = blocking_handle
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
                                                        (
                                                            pool.verified_count(),
                                                            pool.unverified_count(),
                                                        )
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
                                                let ai_bridge = g.mcp_ai_bridge();
                                                let defender_authorized = g
                                                    .verify_mcp_capability_token(
                                                        agent_capability.as_deref(),
                                                    );
                                                (
                                                    block_count,
                                                    mempool_counts,
                                                    peer_count,
                                                    state_heights,
                                                    ai_bridge,
                                                    defender_authorized,
                                                )
                                            })
                                        })
                                        .unwrap_or((0, None, None, None, None, false));
                                let reader = LiveMcpReader {
                                    block_count,
                                    node_version,
                                    mempool_counts,
                                    peer_count,
                                    state_heights,
                                    handle: blocking_handle,
                                    disabled: blocking_disabled,
                                    rate_limiter: blocking_limiter,
                                    client_ip,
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

pub(crate) fn build_ws_route(
    bridge: std::sync::Arc<super::ws::WsEventBridge>,
    subscription_mgr: std::sync::Arc<super::ws::SubscriptionManager>,
    auth: Arc<Option<BasicAuth>>,
    ws_limiter: super::rpc_transport::WsConnectionLimiter,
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
                // an Origin header, its host:port must match the Host header.
                if let Some(origin_val) = parts.headers.get(ORIGIN).and_then(|v| v.to_str().ok()) {
                    let origin_authority = url::Url::parse(origin_val).ok().and_then(|u| {
                        u.host_str().map(|h| match u.port() {
                            Some(p) => format!("{h}:{p}"),
                            None => h.to_string(),
                        })
                    });
                    let host_hdr = parts
                        .headers
                        .get(axum::http::header::HOST)
                        .and_then(|v| v.to_str().ok());
                    let same_origin = match (origin_authority.as_deref(), host_hdr) {
                        (Some(orig), Some(host)) => {
                            orig.eq_ignore_ascii_case(host)
                                || host
                                    .split_once(':')
                                    .is_some_and(|(h, _)| orig.eq_ignore_ascii_case(h))
                        }
                        _ => false,
                    };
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
                let event_rx = bridge.subscribe();
                let replay_bridge = Arc::clone(&bridge);
                let mgr = subscription_mgr.clone();
                ws.max_frame_size(64 * 1024)
                    .max_message_size(64 * 1024)
                    .on_upgrade(move |socket| async move {
                        let _ws_guard = ws_guard;
                        super::ws::ws_handler_with_replay(
                            socket,
                            event_rx,
                            mgr,
                            Some(replay_bridge),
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
