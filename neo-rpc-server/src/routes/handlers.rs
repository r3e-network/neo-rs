use super::cors::{BasicAuth, apply_cors, verify_basic_auth};
use super::{
    MAX_PARAMS_DEPTH, RequestOutcome, RpcFilters, RpcQueryParams, RpcResponseBody,
    build_http_response_body, error_response, exceeds_max_depth, success_raw_response,
    success_response,
};
use crate::rpc_error::RpcError;
use crate::rpc_server::{RPC_ERR_TOTAL, RPC_REQ_TOTAL, RpcHandler, RpcServer};
use crate::rpc_server_settings::UnhandledExceptionPolicy;
use axum::http::header::HeaderValue;
use axum::response::Response as HttpResponse;
use bytes::Bytes;
use neo_cryptography::Base64;
use parking_lot::RwLock;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tracing::error;

/// Maximum wall-clock duration allowed for one JSON-RPC batch request.
const BATCH_MAX_WALL_CLOCK: Duration = Duration::from_secs(10);
/// Maximum number of CPU/I/O-heavy VM or state-proof calls allowed in one batch.
/// Keeping this bounded prevents a single permit-holding batch from starving the
/// blocking pool for `N * DEFAULT_RPC_VM_TIMEOUT`.
const BATCH_MAX_HEAVY_CALLS: usize = 8;
/// Maximum cumulative `gasconsumed` (in datoshi, 200 GAS) across VM calls in one batch.
const BATCH_MAX_CUMULATIVE_GAS: i64 = 20_000_000_000;

/// Returns whether `method_key` (lowercased) invokes heavy VM execution or
/// multi-entry state/proof scans guarded by [`crate::rpc_transport::HeavyCallLimiter`].
pub(super) fn is_heavy_rpc_method(method_key: &str) -> bool {
    matches!(
        method_key,
        "invokescript"
            | "invokefunction"
            | "invokecontractverify"
            | "experimental_agentsimulatetransaction"
            | "getproof"
            | "findstates"
    ) || method_key.starts_with("debugtrace")
}

#[derive(Clone, Copy)]
struct BatchBudget {
    started: Instant,
    max_wall_clock: Duration,
    heavy_calls: usize,
    max_heavy_calls: usize,
    cumulative_gas: i64,
    max_cumulative_gas: i64,
}

impl BatchBudget {
    fn new(max_wall_clock: Duration, max_heavy_calls: usize, max_cumulative_gas: i64) -> Self {
        Self {
            started: Instant::now(),
            max_wall_clock,
            heavy_calls: 0,
            max_heavy_calls,
            cumulative_gas: 0,
            max_cumulative_gas,
        }
    }

    fn is_exhausted(&self) -> bool {
        self.started.elapsed() >= self.max_wall_clock
            || self.heavy_calls >= self.max_heavy_calls
            || self.cumulative_gas >= self.max_cumulative_gas
    }

    fn record_response(&mut self, is_heavy: bool, response: &RpcResponseBody) {
        if !is_heavy {
            return;
        }
        self.heavy_calls = self.heavy_calls.saturating_add(1);
        if let Some(gas) = extract_gas_consumed(response) {
            self.cumulative_gas = self.cumulative_gas.saturating_add(gas);
        }
    }
}

fn extract_gas_consumed(response: &RpcResponseBody) -> Option<i64> {
    let parse_from_value = |v: &Value| -> Option<i64> {
        let gas = v.get("result")?.get("gasconsumed")?;
        gas.as_i64()
            .or_else(|| gas.as_str().and_then(|s| s.parse::<i64>().ok()))
    };
    match response {
        RpcResponseBody::Value(v) => parse_from_value(v),
        RpcResponseBody::Raw(bytes) => extract_gas_consumed_streaming(bytes),
    }
}

/// Extracts `result.gasconsumed` from raw JSON bytes without allocating a full
/// `serde_json::Value` DOM tree (important for large batch `invokescript` replies).
fn extract_gas_consumed_streaming(bytes: &[u8]) -> Option<i64> {
    struct GasValue(Option<i64>);
    impl<'de> serde::Deserialize<'de> for GasValue {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = GasValue;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("gasconsumed integer or numeric string")
                }
                fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(GasValue(Some(v)))
                }
                fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(GasValue(i64::try_from(v).ok()))
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(GasValue(v.parse::<i64>().ok()))
                }
                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(GasValue(None))
                }
                fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(GasValue(None))
                }
                fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(GasValue(None))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                    Ok(GasValue(None))
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    while map
                        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                        .is_some()
                    {}
                    Ok(GasValue(None))
                }
            }
            deserializer.deserialize_any(V)
        }
    }

    struct ResultObject(Option<i64>);
    impl<'de> serde::Deserialize<'de> for ResultObject {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = ResultObject;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("JSON-RPC result object or ignored value")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut gas = None;
                    while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                        if key == "gasconsumed" {
                            gas = map.next_value::<GasValue>()?.0;
                        } else {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                    Ok(ResultObject(gas))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                    Ok(ResultObject(None))
                }
                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(ResultObject(None))
                }
                fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(ResultObject(None))
                }
                fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(ResultObject(None))
                }
                fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(ResultObject(None))
                }
                fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(ResultObject(None))
                }
                fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(ResultObject(None))
                }
            }
            deserializer.deserialize_any(V)
        }
    }

    struct Envelope(Option<i64>);
    impl<'de> serde::Deserialize<'de> for Envelope {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = Envelope;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("JSON-RPC response object")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut gas = None;
                    while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                        if key == "result" {
                            gas = map.next_value::<ResultObject>()?.0;
                        } else {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                    Ok(Envelope(gas))
                }
            }
            deserializer.deserialize_map(V)
        }
    }

    serde_json::from_slice::<Envelope>(bytes).ok()?.0
}

fn heavy_rpc_busy_error() -> RpcError {
    RpcError::new(
        -32000,
        "Server busy: heavy RPC concurrency limit reached",
        None,
    )
}

#[inline]
fn starts_with_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle))
}

/// Single-pass zero-allocation pre-check that returns `false` only when `body`
/// contains no JSON escapes and none of the ASCII substrings matched by
/// [`is_heavy_rpc_method`] (case-insensitively), allowing light RPC requests to
/// skip the preliminary `MethodPeek` JSON parse completely.
pub(super) fn body_contains_heavy_method_hint(body: &[u8]) -> bool {
    for (idx, &byte) in body.iter().enumerate() {
        if byte == b'\\' {
            return true;
        }
        let rest = &body[idx..];
        let matched = match byte | 0x20 {
            b'i' => {
                starts_with_ascii_ci(rest, b"invokescript")
                    || starts_with_ascii_ci(rest, b"invokefunction")
                    || starts_with_ascii_ci(rest, b"invokecontractverify")
            }
            b'g' => starts_with_ascii_ci(rest, b"getproof"),
            b'f' => starts_with_ascii_ci(rest, b"findstates"),
            b'd' => starts_with_ascii_ci(rest, b"debugtrace"),
            b'e' => starts_with_ascii_ci(rest, b"experimental_agentsimulatetransaction"),
            _ => false,
        };
        if matched {
            return true;
        }
    }
    false
}

/// Zero-`Value` JSON scanner that counts heavy RPC invocations in a POST body
/// (single object or batch array), handling JSON escapes and tolerating
/// non-string `"method"` fields without aborting the scan of later entries.
pub(super) fn count_heavy_rpc_invocations(body: &[u8]) -> usize {
    if !body_contains_heavy_method_hint(body) {
        return 0;
    }
    struct MethodString(Option<String>);

    impl<'de> serde::Deserialize<'de> for MethodString {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct MethodStringVisitor;
            impl<'de> serde::de::Visitor<'de> for MethodStringVisitor {
                type Value = MethodString;

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("method name string or ignored JSON value")
                }

                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(MethodString(Some(v.to_owned())))
                }

                fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(MethodString(Some(v)))
                }

                fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(MethodString(None))
                }

                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(MethodString(None))
                }

                fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(MethodString(None))
                }

                fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(MethodString(None))
                }

                fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(MethodString(None))
                }

                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                    Ok(MethodString(None))
                }

                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    while map
                        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                        .is_some()
                    {}
                    Ok(MethodString(None))
                }
            }
            deserializer.deserialize_any(MethodStringVisitor)
        }
    }

    struct MethodPeek(usize);

    impl<'de> serde::Deserialize<'de> for MethodPeek {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct PeekVisitor;
            impl<'de> serde::de::Visitor<'de> for PeekVisitor {
                type Value = MethodPeek;

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("JSON-RPC object or batch array")
                }

                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut count = 0usize;
                    while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                        if key == "method" {
                            let method = map.next_value::<MethodString>()?;
                            if let Some(name) = method.0
                                && is_heavy_rpc_method(&name.to_ascii_lowercase())
                            {
                                count = count.saturating_add(1);
                            }
                        } else {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                    Ok(MethodPeek(count))
                }

                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut count = 0usize;
                    while let Some(entry) = seq.next_element::<MethodPeek>()? {
                        count = count.saturating_add(entry.0);
                    }
                    Ok(MethodPeek(count))
                }

                fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(MethodPeek(0))
                }

                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(MethodPeek(0))
                }

                fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(MethodPeek(0))
                }

                fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(MethodPeek(0))
                }

                fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(MethodPeek(0))
                }

                fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(MethodPeek(0))
                }
            }
            deserializer.deserialize_any(PeekVisitor)
        }
    }

    serde_json::from_slice::<MethodPeek>(body).map_or(0, |peek| peek.0)
}

pub(super) fn body_may_invoke_heavy_rpc(body: &[u8]) -> bool {
    count_heavy_rpc_invocations(body) > 0
}

const INLINE_POST_MAX_BYTES: usize = 2048;

/// Returns `true` when `obj` can execute directly on the async Tokio worker
/// thread without `spawn_blocking` (missing/non-string method, disabled,
/// unknown method, or an opted-in `inline_safe` handler guaranteed free of
/// `block_on_rpc` calls).
fn can_execute_object_inline(obj: &Map<String, Value>, filters: &RpcFilters) -> bool {
    let Some(Value::String(method)) = obj.get("method") else {
        return true;
    };
    let method_key = method.to_ascii_lowercase();
    if filters.disabled.contains(&method_key) {
        return true;
    }
    let Some(server_arc) = filters.server.upgrade() else {
        return true;
    };
    let Some(handler) = lookup_rpc_handler(&server_arc, &method_key) else {
        return true;
    };
    if !handler.is_inline_safe() {
        return false;
    }
    // `getconnectioncount` and `getversion` only stay non-blocking when the
    // cached `LocalNode` handle is already attached (fallback calls `block_on_rpc`).
    if matches!(method_key.as_str(), "getconnectioncount" | "getversion") {
        return server_arc
            .read()
            .system()
            .context()
            .local_node_service()
            .ok()
            .flatten()
            .is_some();
    }
    true
}

pub(super) async fn dispatch_direct_rpc_call(
    filters: RpcFilters,
    remote: Option<SocketAddr>,
    origin: Option<HeaderValue>,
    auth_header: Option<String>,
    method: &'static str,
    params: Vec<Value>,
) -> HttpResponse {
    let client_ip = remote.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |addr| addr.ip());
    let mut obj = Map::with_capacity(4);
    obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    obj.insert("id".to_string(), Value::from(1));
    obj.insert("method".to_string(), Value::String(method.to_string()));
    obj.insert("params".to_string(), Value::Array(params));

    let (response, unauthorized) = if can_execute_object_inline(&obj, &filters) {
        let outcome = process_object(obj, &filters, auth_header.as_deref(), Some(client_ip));
        (outcome.response, outcome.unauthorized)
    } else {
        let heavy_permit = if is_heavy_rpc_method(method) {
            if let Some(srv) = filters.server.upgrade() {
                let limiter = srv.read().heavy_rpc_limiter();
                drop(srv);
                match limiter
                    .acquire_timeout(crate::rpc_transport::HEAVY_RPC_WAIT_TIMEOUT)
                    .await
                {
                    Some(permit) => Some(permit),
                    None => {
                        let mut http_response = build_http_response_body(
                            Some(RpcResponseBody::Value(error_response(
                                None,
                                heavy_rpc_busy_error(),
                            ))),
                            false,
                            false,
                        );
                        apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
                        return http_response;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let blocking_filters = filters.clone();
        let blocking_auth = auth_header.clone();
        let client_key = crate::client_identity::current_client_key();
        tokio::task::spawn_blocking(move || {
            let _client_key_guard = crate::client_identity::enter_blocking_client_key(client_key);
            let _heavy_scope = heavy_permit
                .as_ref()
                .map(|_| crate::rpc_transport::enter_heavy_permit_held());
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
            error!(target: "neo::rpc", error = %err, "REST RPC worker task failed");
            (
                Some(RpcResponseBody::Value(error_response(
                    None,
                    RpcError::internal_server_error(),
                ))),
                false,
            )
        })
    };

    let challenge = unauthorized && should_challenge(&filters, auth_header.as_deref());
    let mut http_response = build_http_response_body(response, unauthorized, challenge);
    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
    http_response
}

pub(super) async fn handle_post_request(
    filters: RpcFilters,
    remote: Option<SocketAddr>,
    origin: Option<HeaderValue>,
    auth_header: Option<String>,
    body: Bytes,
) -> HttpResponse {
    let client_ip = remote.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |addr| addr.ip());

    // Acquire heavy-RPC semaphore asynchronously BEFORE entering `spawn_blocking`
    // so saturated callers wait with zero OS blocking thread occupancy.
    let heavy_permit = if body_may_invoke_heavy_rpc(body.as_ref()) {
        if let Some(srv) = filters.server.upgrade() {
            let limiter = srv.read().heavy_rpc_limiter();
            drop(srv);
            match limiter
                .acquire_timeout(crate::rpc_transport::HEAVY_RPC_WAIT_TIMEOUT)
                .await
            {
                Some(permit) => Some(permit),
                None => {
                    let mut http_response = build_http_response_body(
                        Some(RpcResponseBody::Value(error_response(
                            None,
                            heavy_rpc_busy_error(),
                        ))),
                        false,
                        false,
                    );
                    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
                    return http_response;
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    // Fast path for small non-batch light RPCs: parse once and run inline on the
    // async worker thread when the handler is verified `inline_safe`. Non-inline
    // parsed objects move straight into `spawn_blocking` without re-parsing.
    let trimmed_first = body.iter().copied().find(|b| !b.is_ascii_whitespace());
    let (response, unauthorized) = if heavy_permit.is_none()
        && body.len() <= INLINE_POST_MAX_BYTES
        && trimmed_first != Some(b'[')
    {
        match serde_json::from_slice::<Value>(body.as_ref()) {
            Ok(value) if exceeds_max_depth(&value, MAX_PARAMS_DEPTH) => {
                rejected_request_raw(&filters, Some(client_ip), RpcError::bad_request())
            }
            Ok(Value::Object(obj)) => {
                if can_execute_object_inline(&obj, &filters) {
                    let outcome =
                        process_object(obj, &filters, auth_header.as_deref(), Some(client_ip));
                    (outcome.response, outcome.unauthorized)
                } else {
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
                        error!(target: "neo::rpc", error = %err, "RPC POST worker task failed");
                        (
                            Some(RpcResponseBody::Value(error_response(
                                None,
                                RpcError::internal_server_error(),
                            ))),
                            false,
                        )
                    })
                }
            }
            Ok(_) => rejected_request_raw(&filters, Some(client_ip), RpcError::invalid_request()),
            Err(_) => rejected_request_raw(&filters, Some(client_ip), RpcError::bad_request()),
        }
    } else {
        // A11: do not pre-charge Standard here — process_object charges the method tier once.
        // Offload synchronous RPC execution (VM, MDBX, MPT proofs, scrypt, batches)
        // so Tokio worker threads stay responsive for P2P, health, and timers.
        let blocking_filters = filters.clone();
        let blocking_auth = auth_header.clone();
        let client_key = crate::client_identity::current_client_key();
        tokio::task::spawn_blocking(move || {
            let _client_key_guard = crate::client_identity::enter_blocking_client_key(client_key);
            let _heavy_scope = heavy_permit
                .as_ref()
                .map(|_| crate::rpc_transport::enter_heavy_permit_held());
            process_body_raw(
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
                Some(RpcResponseBody::Value(error_response(
                    None,
                    RpcError::internal_server_error(),
                ))),
                false,
            )
        })
    };

    let challenge = unauthorized && should_challenge(&filters, auth_header.as_deref());
    let mut http_response = build_http_response_body(response, unauthorized, challenge);
    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
    http_response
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
) -> HttpResponse {
    let client_ip = remote.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |addr| addr.ip());

    // A11: charge only inside process_object (method tier). Pre-charging doubled GET cost.
    // Oversized / unparsable queries still pay Standard so they cannot bypass the limiter.
    let (response, unauthorized) = if raw_query.len() as u64 > max_query_len {
        rejected_request_raw(&filters, Some(client_ip), RpcError::bad_request())
    } else {
        let parsed_query = query_to_request_value(&raw_query);
        let query_is_heavy = parsed_query
            .as_ref()
            .and_then(|v| v.get("method"))
            .and_then(Value::as_str)
            .is_some_and(|m| is_heavy_rpc_method(&m.to_ascii_lowercase()));
        let heavy_permit = if query_is_heavy {
            if let Some(srv) = filters.server.upgrade() {
                let limiter = srv.read().heavy_rpc_limiter();
                drop(srv);
                match limiter
                    .acquire_timeout(crate::rpc_transport::HEAVY_RPC_WAIT_TIMEOUT)
                    .await
                {
                    Some(permit) => Some(permit),
                    None => {
                        let mut http_response = build_http_response_body(
                            Some(RpcResponseBody::Value(error_response(
                                None,
                                heavy_rpc_busy_error(),
                            ))),
                            false,
                            false,
                        );
                        apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
                        return http_response;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let (response, unauthorized) = if !query_is_heavy {
            match parsed_query {
                Some(value) if exceeds_max_depth(&value, MAX_PARAMS_DEPTH) => {
                    rejected_request_raw(&filters, Some(client_ip), RpcError::bad_request())
                }
                Some(Value::Object(obj)) => {
                    let requires_auth = obj
                        .get("method")
                        .and_then(Value::as_str)
                        .and_then(|m| {
                            let key = m.to_ascii_lowercase();
                            filters
                                .server
                                .upgrade()
                                .and_then(|s| s.read().handlers_guard().get(&key).cloned())
                        })
                        .is_some_and(|h| h.descriptor().requires_auth);
                    if requires_auth {
                        (
                            Some(RpcResponseBody::Value(error_response(
                                obj.get("id").cloned(),
                                RpcError::invalid_request().with_data(
                                    "Authenticated and wallet RPC methods require HTTP POST",
                                ),
                            ))),
                            false,
                        )
                    } else if can_execute_object_inline(&obj, &filters) {
                        let outcome =
                            process_object(obj, &filters, auth_header.as_deref(), Some(client_ip));
                        (outcome.response, outcome.unauthorized)
                    } else {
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
                                Some(RpcResponseBody::Value(error_response(
                                    None,
                                    RpcError::internal_server_error(),
                                ))),
                                false,
                            )
                        })
                    }
                }
                Some(_) | None => {
                    rejected_request_raw(&filters, Some(client_ip), RpcError::invalid_request())
                }
            }
        } else {
            let blocking_filters = filters.clone();
            let blocking_auth = auth_header.clone();
            let client_key = crate::client_identity::current_client_key();
            tokio::task::spawn_blocking(move || {
                let _client_key_guard =
                    crate::client_identity::enter_blocking_client_key(client_key);
                let _heavy_scope = heavy_permit
                    .as_ref()
                    .map(|_| crate::rpc_transport::enter_heavy_permit_held());
                match parsed_query {
                    Some(value) if exceeds_max_depth(&value, MAX_PARAMS_DEPTH) => {
                        rejected_request_raw(
                            &blocking_filters,
                            Some(client_ip),
                            RpcError::bad_request(),
                        )
                    }
                    Some(Value::Object(obj)) => {
                        let outcome = process_object(
                            obj,
                            &blocking_filters,
                            blocking_auth.as_deref(),
                            Some(client_ip),
                        );
                        (outcome.response, outcome.unauthorized)
                    }
                    Some(_) | None => rejected_request_raw(
                        &blocking_filters,
                        Some(client_ip),
                        RpcError::invalid_request(),
                    ),
                }
            })
            .await
            .unwrap_or_else(|err| {
                error!(target: "neo::rpc", error = %err, "RPC GET worker task failed");
                (
                    Some(RpcResponseBody::Value(error_response(
                        None,
                        RpcError::internal_server_error(),
                    ))),
                    false,
                )
            })
        };
        (response, unauthorized)
    };

    let challenge = unauthorized && should_challenge(&filters, auth_header.as_deref());
    let mut http_response = build_http_response_body(response, unauthorized, challenge);
    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
    http_response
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
fn rejected_request_raw(
    filters: &RpcFilters,
    client_ip: Option<IpAddr>,
    error: RpcError,
) -> (Option<RpcResponseBody>, bool) {
    if let Some(outcome) = charge_standard_rate_limit(filters, client_ip) {
        (outcome.response, outcome.unauthorized)
    } else {
        (
            Some(RpcResponseBody::Value(error_response(None, error))),
            false,
        )
    }
}

#[cfg(test)]
pub(super) fn process_body(
    filters: &RpcFilters,
    auth_header: Option<&str>,
    body: &[u8],
    client_ip: Option<IpAddr>,
) -> (Option<Value>, bool) {
    let (resp, unauth) = process_body_raw(filters, auth_header, body, client_ip);
    (resp.map(RpcResponseBody::into_value), unauth)
}

pub(super) fn process_body_raw(
    filters: &RpcFilters,
    auth_header: Option<&str>,
    body: &[u8],
    client_ip: Option<IpAddr>,
) -> (Option<RpcResponseBody>, bool) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return rejected_request_raw(filters, client_ip, RpcError::bad_request()),
    };
    if exceeds_max_depth(&parsed, MAX_PARAMS_DEPTH) {
        return rejected_request_raw(filters, client_ip, RpcError::bad_request());
    }

    match parsed {
        Value::Array(entries) => process_array(entries, filters, auth_header, client_ip),
        Value::Object(obj) => {
            let outcome = process_object(obj, filters, auth_header, client_ip);
            (outcome.response, outcome.unauthorized)
        }
        _ => rejected_request_raw(filters, client_ip, RpcError::invalid_request()),
    }
}

fn process_array(
    entries: Vec<Value>,
    filters: &RpcFilters,
    auth_header: Option<&str>,
    client_ip: Option<IpAddr>,
) -> (Option<RpcResponseBody>, bool) {
    process_array_with_budget(
        entries,
        filters,
        auth_header,
        client_ip,
        BATCH_MAX_WALL_CLOCK,
        BATCH_MAX_HEAVY_CALLS,
        BATCH_MAX_CUMULATIVE_GAS,
    )
}

pub(super) fn process_array_with_budget(
    entries: Vec<Value>,
    filters: &RpcFilters,
    auth_header: Option<&str>,
    client_ip: Option<IpAddr>,
    max_wall_clock: Duration,
    max_heavy_calls: usize,
    max_cumulative_gas: i64,
) -> (Option<RpcResponseBody>, bool) {
    // Refused whole, so each is charged once at the Standard tier.
    if entries.is_empty() {
        return rejected_request_raw(filters, client_ip, RpcError::invalid_request());
    }

    if entries.len() > filters.max_batch_size {
        return rejected_request_raw(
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

    let mut budget = BatchBudget::new(max_wall_clock, max_heavy_calls, max_cumulative_gas);
    let mut responses: Vec<RpcResponseBody> = Vec::with_capacity(entries.len());
    let mut unauthorized = false;
    let mut has_raw = false;
    for entry in entries {
        match entry {
            Value::Object(obj) => {
                if budget.is_exhausted() {
                    if let Some(id) = obj.get("id").cloned() {
                        RPC_ERR_TOTAL.inc();
                        responses.push(RpcResponseBody::Value(error_response(
                            Some(id),
                            RpcError::new(-32000, "Batch execution budget exceeded", None),
                        )));
                    }
                    continue;
                }
                let is_heavy = obj
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|m| is_heavy_rpc_method(&m.to_ascii_lowercase()));
                let outcome = process_object(obj, filters, auth_header, client_ip);
                unauthorized |= outcome.unauthorized;
                if let Some(response) = outcome.response {
                    budget.record_response(is_heavy, &response);
                    has_raw |= matches!(response, RpcResponseBody::Raw(_));
                    responses.push(response);
                } else if is_heavy {
                    budget.heavy_calls = budget.heavy_calls.saturating_add(1);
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
                if let Some(response) = outcome.response {
                    has_raw |= matches!(response, RpcResponseBody::Raw(_));
                    responses.push(response);
                }
            }
        }
    }

    if responses.is_empty() {
        (None, unauthorized)
    } else if has_raw {
        let mut out = Vec::with_capacity(responses.len() * 64 + 2);
        out.push(b'[');
        for (i, entry) in responses.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            entry.write_into(&mut out);
        }
        out.push(b']');
        (Some(RpcResponseBody::Raw(out)), unauthorized)
    } else {
        let values = responses
            .into_iter()
            .filter_map(|r| match r {
                RpcResponseBody::Value(v) => Some(v),
                RpcResponseBody::Raw(_) => None,
            })
            .collect();
        (
            Some(RpcResponseBody::Value(Value::Array(values))),
            unauthorized,
        )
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
    let id = obj.remove("id");
    let Some(Value::String(method)) = obj.remove("method") else {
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

    if let Some(raw_callback) = handler.raw_callback() {
        return match invoke_rpc_raw_callback(&server_arc, raw_callback, &method, params.as_slice())
        {
            Ok(raw_json) => {
                RequestOutcome::response_body(success_raw_response(id.as_ref(), &raw_json))
            }
            Err(err) => {
                RPC_ERR_TOTAL.inc();
                RequestOutcome::error(error_response(id, err), false)
            }
        };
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
        return Err(RpcError::method_not_found().with_data(method.to_string()));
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
    let callback = handler.callback();
    invoke_rpc_fn(server_arc, method, || {
        let server_guard = server_arc.read();
        (callback)(&server_guard, params)
    })
}

fn invoke_rpc_raw_callback(
    server_arc: &Arc<RwLock<RpcServer>>,
    callback: Arc<crate::rpc_server::RpcRawCallback>,
    method: &str,
    params: &[Value],
) -> Result<Vec<u8>, RpcError> {
    invoke_rpc_fn(server_arc, method, || {
        let server_guard = server_arc.read();
        (callback)(&server_guard, params)
    })
}

fn invoke_rpc_fn<T>(
    server_arc: &Arc<RwLock<RpcServer>>,
    method: &str,
    call: impl FnOnce() -> Result<T, crate::rpc_error::RpcError>,
) -> Result<T, RpcError> {
    let method_key = method.to_ascii_lowercase();
    if (matches!(method_key.as_str(), "findstates" | "traverseiterator")
        || method_key.starts_with("debugtrace"))
        && server_arc.read().is_emergency_shed_expensive()
    {
        return Err(RpcError::with_code(
            -32000,
            "Server busy: method temporarily shed by autonomous SRE protection",
        ));
    }
    let _heavy_guard =
        if is_heavy_rpc_method(&method_key) && !crate::rpc_transport::heavy_permit_held() {
            let limiter = server_arc.read().heavy_rpc_limiter();
            Some(limiter.try_acquire().ok_or_else(heavy_rpc_busy_error)?)
        } else {
            None
        };
    let policy = server_arc.read().settings().exception_policy;
    let call_result = panic::catch_unwind(AssertUnwindSafe(call));

    match call_result {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(err)) => Err(err),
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
