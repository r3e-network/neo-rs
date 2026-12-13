use super::cors::{BasicAuth, apply_cors, verify_basic_auth};
use super::{
    MAX_PARAMS_DEPTH, RequestOutcome, RpcFilters, RpcQueryParams, build_http_response,
    error_response, exceeds_max_depth, success_response,
};
use crate::rpc_error::RpcError;
use crate::rpc_server::{RPC_ERR_TOTAL, RPC_REQ_TOTAL, RpcHandler, RpcServer};
use crate::rpc_server_settings::{RpcServerSettings, UnhandledExceptionPolicy};
use bytes::Bytes;
use neo_cryptography::Base64;
use parking_lot::RwLock;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Weak};
use tracing::error;
use warp::http::header::HeaderValue;
use warp::reply::Response as HttpResponse;

pub(super) async fn handle_post_request(
    filters: RpcFilters,
    remote: Option<SocketAddr>,
    origin: Option<HeaderValue>,
    auth_header: Option<String>,
    body: Bytes,
) -> Result<HttpResponse, !> {
    let client_ip = remote.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |addr| addr.ip());

    // A11: do not pre-charge Standard here — process_object charges the method tier once.
    // Offload synchronous RPC execution (VM, RocksDB, MPT proofs, scrypt, batches)
    // so Tokio worker threads stay responsive for P2P, health, and timers.
    let blocking_filters = filters.clone();
    let blocking_auth = auth_header.clone();
    let client_key = crate::client_identity::current_client_key();
    let (response, unauthorized) = tokio::task::spawn_blocking(move || {
        let _client_key_guard = crate::client_identity::enter_blocking_client_key(client_key);
        process_body(
            &blocking_filters,
            blocking_auth.as_deref(),
            body.as_ref(),
            Some(client_ip),
        )
    })
    .await
    .unwrap_or_else(|err| {
        error!(target: "neo::rpc", error = %err, "RPC POST worker task failed");
        (
            Some(error_response(None, RpcError::internal_server_error())),
            false,
        )
    });

    let challenge = unauthorized && should_challenge(&filters, auth_header.as_deref());
    let mut http_response = build_http_response(response, unauthorized, challenge);
    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
    Ok(http_response)
}

/// A `WWW-Authenticate` challenge is only useful when credentials are
/// configured and this request did not present them. A request denied for any
/// other reason (a protected method on a server with no usable credentials)
/// has nothing it could supply, so it is refused without a challenge.
fn should_challenge(filters: &RpcFilters, auth_header: Option<&str>) -> bool {
    filters
        .auth
        .as_ref()
        .as_ref()
        .is_some_and(|auth| !verify_basic_auth(auth_header, auth))
}

pub(super) async fn handle_get_request(
    filters: RpcFilters,
    remote: Option<SocketAddr>,
    origin: Option<HeaderValue>,
    auth_header: Option<String>,
    raw_query: String,
    max_query_len: u64,
) -> Result<HttpResponse, !> {
    let client_ip = remote.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |addr| addr.ip());

    // A11: charge only inside process_object (method tier). Pre-charging doubled GET cost.
    // Oversized / unparsable queries still pay Standard so they cannot bypass the limiter.
    let (response, unauthorized) = if raw_query.len() as u64 > max_query_len {
        rejected_request(&filters, Some(client_ip), RpcError::bad_request())
    } else {
        match query_to_request_value(&raw_query) {
            Some(value) if exceeds_max_depth(&value, MAX_PARAMS_DEPTH) => {
                rejected_request(&filters, Some(client_ip), RpcError::bad_request())
            }
            Some(Value::Object(obj)) => {
                let blocking_filters = filters.clone();
                let blocking_auth = auth_header.clone();
                let client_key = crate::client_identity::current_client_key();
                tokio::task::spawn_blocking(move || {
                    let _client_key_guard =
                        crate::client_identity::enter_blocking_client_key(client_key);
                    let outcome = process_object(
                        obj,
                        &blocking_filters,
                        blocking_auth.as_deref(),
                        Some(client_ip),
                    );
                    (outcome.response, outcome.unauthorized)
                })
                .await
                .unwrap_or_else(|err| {
                    error!(target: "neo::rpc", error = %err, "RPC GET worker task failed");
                    (
                        Some(error_response(None, RpcError::internal_server_error())),
                        false,
                    )
                })
            }
            Some(_) | None => {
                rejected_request(&filters, Some(client_ip), RpcError::invalid_request())
            }
        }
    };

    let challenge = unauthorized && should_challenge(&filters, auth_header.as_deref());
    let mut http_response = build_http_response(response, unauthorized, challenge);
    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
    Ok(http_response)
}

fn charge_standard_rate_limit(
    filters: &RpcFilters,
    client_ip: Option<IpAddr>,
) -> Option<RequestOutcome> {
    let (Some(limiter), Some(ip)) = (filters.rate_limiter.as_ref(), client_ip) else {
        return None;
    };
    if limiter.check(ip).is_blocked() {
        RPC_ERR_TOTAL.inc();
        Some(RequestOutcome::error(
            error_response(None, RpcError::too_many_requests()),
            false,
        ))
    } else {
        None
    }
}

/// Answers a rejected request, or a batch that is refused whole: the Standard
/// tier limiter is charged once, so an unparsable or over-limit request, or a
/// batch no entry of which is handed to `process_object`, cannot bypass rate
/// limiting. `error` is the answer unless that charge is refused.
fn rejected_request(
    filters: &RpcFilters,
    client_ip: Option<IpAddr>,
    error: RpcError,
) -> (Option<Value>, bool) {
    if let Some(outcome) = charge_standard_rate_limit(filters, client_ip) {
        (outcome.response, outcome.unauthorized)
    } else {
        (Some(error_response(None, error)), false)
    }
}

pub(super) fn process_body(
    filters: &RpcFilters,
    auth_header: Option<&str>,
    body: &[u8],
    client_ip: Option<IpAddr>,
) -> (Option<Value>, bool) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return rejected_request(filters, client_ip, RpcError::bad_request()),
    };
    if exceeds_max_depth(&parsed, MAX_PARAMS_DEPTH) {
        return rejected_request(filters, client_ip, RpcError::bad_request());
    }

    match parsed {
        Value::Array(entries) => process_array(entries, filters, auth_header, client_ip),
        Value::Object(obj) => {
            let outcome = process_object(obj, filters, auth_header, client_ip);
            (outcome.response, outcome.unauthorized)
        }
        _ => rejected_request(filters, client_ip, RpcError::invalid_request()),
    }
}

fn process_array(
    entries: Vec<Value>,
    filters: &RpcFilters,
    auth_header: Option<&str>,
    client_ip: Option<IpAddr>,
) -> (Option<Value>, bool) {
    // Refused whole, so each is charged once at the Standard tier.
    if entries.is_empty() {
        return rejected_request(filters, client_ip, RpcError::invalid_request());
    }

    if entries.len() > filters.max_batch_size {
        return rejected_request(
            filters,
            client_ip,
            RpcError::new(
                -32600,
                format!(
                    "Batch too large: {} entries exceeds maximum of {}",
                    entries.len(),
                    filters.max_batch_size
                ),
                None,
            ),
        );
    }

    let mut responses = Vec::new();
    let mut unauthorized = false;
    for entry in entries {
        match entry {
            Value::Object(obj) => {
                let outcome = process_object(obj, filters, auth_header, client_ip);
                unauthorized |= outcome.unauthorized;
                if let Some(response) = outcome.response {
                    responses.push(response);
                }
            }
            // Not a request: charged at the Standard tier, as an unparsable
            // request is. A refused charge is that entry's response; the
            // entries after it are still judged by their own tiers.
            _ => {
                let outcome = charge_standard_rate_limit(filters, client_ip).unwrap_or_else(|| {
                    RequestOutcome::error(error_response(None, RpcError::invalid_request()), false)
                });
                unauthorized |= outcome.unauthorized;
                responses.extend(outcome.response);
            }
        }
    }

    if responses.is_empty() {
        (None, unauthorized)
    } else {
        (Some(Value::Array(responses)), unauthorized)
    }
}

fn process_object(
    obj: Map<String, Value>,
    filters: &RpcFilters,
    auth_header: Option<&str>,
    client_ip: Option<IpAddr>,
) -> RequestOutcome {
    let has_id = obj.contains_key("id");
    let outcome = process_request(obj, filters, auth_header, client_ip);
    if has_id {
        outcome
    } else {
        outcome.without_response()
    }
}

fn process_request(
    mut obj: Map<String, Value>,
    filters: &RpcFilters,
    auth_header: Option<&str>,
    client_ip: Option<IpAddr>,
) -> RequestOutcome {
    RPC_REQ_TOTAL.inc();
    let id = obj.get("id").cloned();
    let method_value = obj.remove("method");
    let Some(method) =
        method_value.and_then(|value| value.as_str().map(std::string::ToString::to_string))
    else {
        RPC_ERR_TOTAL.inc();
        if let Some(outcome) = charge_standard_rate_limit(filters, client_ip) {
            return outcome;
        }
        return RequestOutcome::error(error_response(id, RpcError::invalid_request()), false);
    };

    if let (Some(limiter), Some(ip)) = (filters.rate_limiter.as_ref(), client_ip) {
        let check_result = limiter.check_for_method(ip, &method);
        if check_result.is_blocked() {
            RPC_ERR_TOTAL.inc();
            return RequestOutcome::error(error_response(id, RpcError::too_many_requests()), false);
        }
    }

    let params_value = match obj.remove("params") {
        None | Some(Value::Null) => Value::Array(Vec::new()),
        Some(other) => other,
    };
    let Value::Array(params) = params_value else {
        RPC_ERR_TOTAL.inc();
        return RequestOutcome::error(error_response(id, RpcError::invalid_request()), false);
    };

    let authenticated: Option<&BasicAuth> = match filters.auth.as_ref() {
        Some(auth) => {
            let header = auth_header.unwrap_or("").trim();
            if header.is_empty() {
                RPC_ERR_TOTAL.inc();
                return RequestOutcome::error(error_response(id, RpcError::access_denied()), true);
            }
            if !verify_basic_auth(Some(header), auth) {
                RPC_ERR_TOTAL.inc();
                // A19: wrong credentials must also challenge with HTTP 401, not 200 + JSON.
                return RequestOutcome::error(error_response(id, RpcError::access_denied()), true);
            }
            Some(auth)
        }
        None => None,
    };

    let (server_arc, handler) =
        match resolve_rpc_handler(&filters.server, filters.disabled.as_ref(), &method) {
            Ok(resolved) => resolved,
            Err(err) => {
                RPC_ERR_TOTAL.inc();
                return RequestOutcome::error(error_response(id, err), false);
            }
        };

    // R-1: a protected method runs only for a request that authenticated
    // against credentials with a non-empty password. A server with no (or
    // password-less) credentials refuses it outright; peer address, TLS and
    // client identity are not substitutes for authentication.
    if handler.descriptor().requires_auth()
        && !authenticated.is_some_and(BasicAuth::unlocks_protected_methods)
    {
        RPC_ERR_TOTAL.inc();
        return RequestOutcome::error(error_response(id, RpcError::access_denied()), true);
    }

    match invoke_rpc_handler(&server_arc, handler, &method, params.as_slice()) {
        Ok(result) => RequestOutcome::response(success_response(id, result)),
        Err(err) => {
            RPC_ERR_TOTAL.inc();
            RequestOutcome::error(error_response(id, err), false)
        }
    }
}

pub(crate) fn resolve_rpc_handler(
    server: &Weak<RwLock<RpcServer>>,
    disabled: &HashSet<String>,
    method: &str,
) -> Result<(Arc<RwLock<RpcServer>>, Arc<RpcHandler>), RpcError> {
    let method_key = method.to_ascii_lowercase();
    if disabled.contains(&method_key) {
        return Err(RpcError::access_denied());
    }

    let Some(server_arc) = server.upgrade() else {
        return Err(RpcError::internal_server_error());
    };

    let Some(handler) = lookup_rpc_handler(&server_arc, &method_key) else {
        return Err(RpcError::method_not_found()
            .with_data(format!("The method '{method}' doesn't exists.")));
    };

    Ok((server_arc, handler))
}

pub(crate) fn lookup_rpc_handler(
    server_arc: &Arc<RwLock<RpcServer>>,
    method_key: &str,
) -> Option<Arc<RpcHandler>> {
    let server_guard = server_arc.read();
    let guard = server_guard.handlers_guard();
    guard.get(method_key).cloned()
}

pub(crate) fn invoke_rpc_handler(
    server_arc: &Arc<RwLock<RpcServer>>,
    handler: Arc<RpcHandler>,
    method: &str,
    params: &[Value],
) -> Result<Value, RpcError> {
    let policy = RpcServerSettings::current().exception_policy();
    let callback = handler.callback();
    let call_result = panic::catch_unwind(AssertUnwindSafe(|| {
        let server_guard = server_arc.read();
        (callback)(&server_guard, params)
    }));

    match call_result {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(err)) => Err(RpcError::from(err)),
        Err(payload) => {
            error!(
                target: "neo::rpc",
                method,
                error = panic_message(&payload),
                "rpc handler panicked"
            );
            match policy {
                UnhandledExceptionPolicy::StopPlugin => {
                    let mut server = server_arc.write();
                    server.stop_rpc_server();
                }
                UnhandledExceptionPolicy::StopNode => std::process::exit(1),
                UnhandledExceptionPolicy::Terminate => std::process::abort(),
                UnhandledExceptionPolicy::Ignore
                | UnhandledExceptionPolicy::Log
                | UnhandledExceptionPolicy::Continue => {}
            }
            Err(RpcError::internal_server_error())
        }
    }
}

pub(super) fn query_to_request_value(raw_query: &str) -> Option<Value> {
    let query: RpcQueryParams = serde_urlencoded::from_str(raw_query).ok()?;

    let method = query.method?;
    let id = query.id?;
    let params_raw = query.params?;
    let params_value = parse_query_params(&params_raw)?;

    let mut obj = Map::new();
    if let Some(jsonrpc) = query.jsonrpc {
        obj.insert("jsonrpc".to_string(), Value::String(jsonrpc));
    }
    obj.insert("id".to_string(), Value::String(id));
    obj.insert("method".to_string(), Value::String(method));
    obj.insert("params".to_string(), params_value);
    Some(Value::Object(obj))
}

fn parse_query_params(input: &str) -> Option<Value> {
    let decoded = Base64::try_decode(input)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .or_else(|| serde_json::from_str::<Value>(input).ok())?;

    matches!(decoded, Value::Array(_)).then_some(decoded)
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "panic".to_string()
    }
}
