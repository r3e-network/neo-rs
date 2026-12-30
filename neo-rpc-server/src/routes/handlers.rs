use super::cors::{BasicAuth, apply_cors, verify_basic_auth};
use super::{
    MAX_PARAMS_DEPTH, RequestOutcome, RpcFilters, RpcQueryParams, RpcResponseBody,
    build_http_response_body, error_response, exceeds_max_depth, run_blocking_job,
    success_raw_response, success_response,
};
use crate::rpc_error::RpcError;
use crate::rpc_helpers::rpc_method_key;
use crate::rpc_server::{
    RPC_AUTH_FAILED_TOTAL, RPC_DISABLED_METHOD_DENIED_TOTAL, RPC_ERR_TOTAL, RPC_REQ_TOTAL,
    RpcHandler, RpcServer,
};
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
/// Additional count limit for proofs, scans, tracing and experimental calls.
/// Standard invokes use the configured batch size, elapsed time and total GAS.
const BATCH_MAX_OTHER_HEAVY_CALLS: usize = 8;
/// Maximum cumulative `gasconsumed` (in datoshi, 200 GAS) across VM calls in one batch.
const BATCH_MAX_CUMULATIVE_GAS: i64 = 20_000_000_000;

enum HeavyRpc {
    Invoke,
    Other,
}

fn heavy_rpc_kind(method_key: &str) -> Option<HeavyRpc> {
    match method_key {
        "invokescript" | "invokefunction" | "invokecontractverify" => Some(HeavyRpc::Invoke),
        "calculatenetworkfee"
        | "experimental_agentsimulatetransaction"
        | "experimental_getblocktransfersrange"
        | "experimental_getbatchnep17balances"
        | "experimental_validaterawtransaction"
        | "experimental_getstoragewithproof"
        | "getproof"
        | "findstates"
        | "getnep17balances"
        | "getnep11balances"
        | "getnep11properties"
        | "getnep11propertiesbycontracthashtokenid" => Some(HeavyRpc::Other),
        key if key.starts_with("experimental_debugtrace") || key.starts_with("debugtrace") => {
            Some(HeavyRpc::Other)
        }
        _ => None,
    }
}

/// Both kinds still require a [`crate::rpc_transport::HeavyCallLimiter`] permit.
pub(super) fn is_heavy_rpc_method(method_key: &str) -> bool {
    heavy_rpc_kind(method_key).is_some()
}

/// Only these native read contracts may be skipped when the caller goes away.
/// In particular, a plugin name starting with "get" is not sufficient.
fn is_cancellable_read(method_key: &str) -> bool {
    matches!(
        method_key,
        "getblock"
            | "getblockcount"
            | "getblockheadercount"
            | "getbestblockhash"
            | "getblockheader"
            | "getblockhash"
            | "getversion"
            | "getrawtransaction"
            | "gettransactionheight"
            | "getrawmempool"
            | "getapplicationlog"
            | "getcontractstate"
            | "getstorage"
            | "findstorage"
            | "getnativecontracts"
            | "getnextblockvalidators"
            | "getcandidates"
            | "getcommittee"
            | "getunclaimedgas"
            | "getstateroot"
            | "getstate"
            | "experimental_getstoragewithproof"
            | "experimental_getblockapplicationlogs"
            | "experimental_getblocktransfers"
            | "experimental_getblocktransfersrange"
            | "experimental_gettransactionstatus"
            | "experimental_getfeeinfo"
            | "experimental_getbatchnep17balances"
            | "experimental_validaterawtransaction"
            | "getproof"
            | "findstates"
    )
}

fn is_read_request(obj: &Map<String, Value>) -> bool {
    obj.contains_key("id")
        && obj
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|m| is_cancellable_read(&rpc_method_key(m)))
}

#[derive(Clone, Copy)]
struct BatchBudget {
    started: Instant,
    max_wall_clock: Duration,
    other_heavy_calls: usize,
    max_other_heavy_calls: usize,
    cumulative_gas: i64,
    max_cumulative_gas: i64,
}

impl BatchBudget {
    fn new(
        max_wall_clock: Duration,
        max_other_heavy_calls: usize,
        max_cumulative_gas: i64,
    ) -> Self {
        Self {
            started: Instant::now(),
            max_wall_clock,
            other_heavy_calls: 0,
            max_other_heavy_calls,
            cumulative_gas: 0,
            max_cumulative_gas,
        }
    }

    fn is_exhausted(&self) -> bool {
        self.started.elapsed() >= self.max_wall_clock
            || self.other_heavy_calls >= self.max_other_heavy_calls
            || self.cumulative_gas >= self.max_cumulative_gas
    }

    fn record_response(&mut self, kind: HeavyRpc, response: &RpcResponseBody) {
        if matches!(kind, HeavyRpc::Other) {
            self.other_heavy_calls += 1;
        }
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

fn server_busy_error() -> RpcError {
    RpcError::new(-32000, "RPC server busy; retry", None)
}

async fn acquire_heavy_permit(
    filters: &RpcFilters,
    heavy: bool,
) -> Result<Option<crate::rpc_transport::OwnedHeavyCallPermit>, RpcError> {
    if !heavy {
        return Ok(None);
    }
    let Some(server) = filters.server.upgrade() else {
        return Ok(None);
    };
    let limiter = server
        .try_read()
        .ok_or_else(server_busy_error)?
        .heavy_rpc_limiter();
    drop(server);
    limiter
        .acquire_timeout(crate::rpc_transport::HEAVY_RPC_WAIT_TIMEOUT)
        .await
        .map(Some)
        .ok_or_else(heavy_rpc_busy_error)
}

// A rejected single call still goes through method-tier charging and authentication.
// Preserve its ID, notification semantics, challenge and CORS headers.
fn busy_response(
    request: Option<Value>,
    filters: &RpcFilters,
    auth: Option<&str>,
    client_ip: IpAddr,
    origin: Option<&HeaderValue>,
    error: RpcError,
) -> HttpResponse {
    let auth_verdict = evaluate_auth(filters, auth);
    let (response, unauthorized) = match request {
        Some(value) if exceeds_max_depth(&value, MAX_PARAMS_DEPTH) => {
            rejected_request_raw(filters, Some(client_ip), RpcError::bad_request())
        }
        Some(Value::Object(obj)) => {
            let has_id = obj.contains_key("id");
            let outcome =
                process_request_with_auth(obj, filters, auth_verdict, Some(client_ip), Some(error));
            (outcome.response.filter(|_| has_id), outcome.unauthorized)
        }
        _ => rejected_request_raw(filters, Some(client_ip), error),
    };
    let challenge = unauthorized && auth_verdict.should_challenge();
    let mut response = build_http_response_body(response, unauthorized, challenge);
    apply_cors(&mut response, filters.cors.as_ref(), origin);
    response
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
            b'c' => starts_with_ascii_ci(rest, b"calculatenetworkfee"),
            b'g' => {
                starts_with_ascii_ci(rest, b"getproof")
                    || starts_with_ascii_ci(rest, b"getnep17balances")
                    || starts_with_ascii_ci(rest, b"getnep11balances")
                    || starts_with_ascii_ci(rest, b"getnep11properties")
            }
            b'f' => starts_with_ascii_ci(rest, b"findstates"),
            b'd' => starts_with_ascii_ci(rest, b"debugtrace"),
            b'e' => {
                starts_with_ascii_ci(rest, b"experimental_agentsimulatetransaction")
                    || starts_with_ascii_ci(rest, b"experimental_getblocktransfersrange")
                    || starts_with_ascii_ci(rest, b"experimental_getbatchnep17balances")
                    || starts_with_ascii_ci(rest, b"experimental_validaterawtransaction")
                    || starts_with_ascii_ci(rest, b"experimental_getstoragewithproof")
                    || starts_with_ascii_ci(rest, b"experimental_debugtrace")
            }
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
/// Also identify pure read requests in this same pass, to allow a queued
/// request to release a heavy permit on disconnect. Light bodies skip the scan.
pub(super) fn scan_post_methods(body: &[u8], max_batch_size: usize) -> (usize, bool) {
    if !body_contains_heavy_method_hint(body) {
        return (0, false);
    }
    // Consume the borrowed name now, while escaped strings are still valid.
    #[derive(Default)]
    struct MethodFlags {
        heavy: bool,
        cancellable: bool,
    }

    impl<'de> serde::Deserialize<'de> for MethodFlags {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct MethodVisitor;
            impl<'de> serde::de::Visitor<'de> for MethodVisitor {
                type Value = MethodFlags;

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("method name string or ignored JSON value")
                }

                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    let key = rpc_method_key(v);
                    Ok(MethodFlags {
                        heavy: is_heavy_rpc_method(&key),
                        cancellable: is_cancellable_read(&key),
                    })
                }

                fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(MethodFlags::default())
                }

                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(MethodFlags::default())
                }

                fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(MethodFlags::default())
                }

                fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(MethodFlags::default())
                }

                fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(MethodFlags::default())
                }

                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                    Ok(MethodFlags::default())
                }

                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    while map
                        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                        .is_some()
                    {}
                    Ok(MethodFlags::default())
                }
            }
            deserializer.deserialize_any(MethodVisitor)
        }
    }

    // Match decoded field names directly, without owning every key in a batch.
    #[derive(serde::Deserialize)]
    #[serde(field_identifier, rename_all = "lowercase")]
    enum Key {
        Method,
        Id,
        #[serde(other)]
        Other,
    }

    #[derive(Default)]
    struct MethodPeek {
        heavy: usize,
        reads_only: bool,
        batch_len: usize,
    }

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
                    let mut read = None;
                    let mut has_id = false;
                    while let Some(key) = map.next_key::<Key>()? {
                        if matches!(key, Key::Method) {
                            let method = map.next_value::<MethodFlags>()?;
                            if method.heavy {
                                count = count.saturating_add(1);
                            }
                            // Ambiguous duplicate keys must never opt in.
                            read = Some(read.is_none() && method.cancellable);
                        } else {
                            has_id |= matches!(key, Key::Id);
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                    // Notifications never execute, so they need no heavy permit.
                    if !has_id {
                        return Ok(MethodPeek::default());
                    }
                    Ok(MethodPeek {
                        heavy: count,
                        reads_only: read == Some(true),
                        batch_len: 0,
                    })
                }

                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut batch = MethodPeek {
                        reads_only: true,
                        ..Default::default()
                    };
                    while let Some(entry) = seq.next_element::<MethodPeek>()? {
                        // A nested array is one invalid entry, never a sub-batch.
                        batch.batch_len += 1;
                        if entry.batch_len == 0 {
                            batch.heavy = batch.heavy.saturating_add(entry.heavy);
                        }
                        batch.reads_only &= entry.batch_len == 0 && entry.reads_only;
                    }
                    batch.reads_only &= batch.batch_len > 0;
                    Ok(batch)
                }

                fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(MethodPeek::default())
                }

                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(MethodPeek::default())
                }

                fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(MethodPeek::default())
                }

                fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(MethodPeek::default())
                }

                fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(MethodPeek::default())
                }

                fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(MethodPeek::default())
                }
            }
            deserializer.deserialize_any(PeekVisitor)
        }
    }

    let peek = serde_json::from_slice::<MethodPeek>(body).unwrap_or_default();
    // Only skip the permit. Normal parsing, depth checks, charging and the
    // batch-size error still happen together in the worker.
    if peek.batch_len > max_batch_size {
        return (0, false);
    }
    (peek.heavy, peek.reads_only)
}

#[cfg(test)]
pub(super) fn count_heavy_rpc_invocations(body: &[u8]) -> usize {
    scan_post_methods(body, usize::MAX).0
}

#[cfg(test)]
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
    let method_key = rpc_method_key(method);
    if filters.disabled.contains(method_key.as_ref()) {
        return true;
    }
    let Some(server_arc) = filters.server.upgrade() else {
        return true;
    };
    let Some(server) = server_arc.try_read() else {
        return false;
    };
    let Some(handler) = server.handlers_guard().get(method_key.as_ref()).cloned() else {
        return true;
    };
    if !handler.is_inline_safe() {
        return false;
    }
    // MDBX may wait for a free reader slot. Keep the in-memory reads inline.
    if matches!(
        method_key.as_ref(),
        "getblockcount"
            | "getblockheadercount"
            | "getbestblockhash"
            | "getstateroot"
            | "getstateheight"
    ) {
        return !server.system().store().is_memory_mapped();
    }
    // `getconnectioncount` only stays non-blocking when the
    // cached `LocalNode` handle is already attached (fallback calls `block_on_rpc`).
    if method_key == "getconnectioncount" {
        return server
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

    let auth_verdict = evaluate_auth(&filters, auth_header.as_deref());
    let (response, unauthorized) = if can_execute_object_inline(&obj, &filters) {
        let outcome = process_object_with_auth(obj, &filters, auth_verdict, Some(client_ip));
        (outcome.response, outcome.unauthorized)
    } else {
        let heavy_permit = match acquire_heavy_permit(&filters, is_heavy_rpc_method(method)).await {
            Ok(permit) => permit,
            Err(error) => {
                return busy_response(
                    Some(Value::Object(obj)),
                    &filters,
                    auth_header.as_deref(),
                    client_ip,
                    origin.as_ref(),
                    error,
                );
            }
        };
        let blocking_filters = filters.clone();
        let client_key = crate::client_identity::current_client_key();
        run_blocking_job(is_cancellable_read(method), move || {
            let _client_key_guard = crate::client_identity::enter_blocking_client_key(client_key);
            let _heavy_scope = heavy_permit
                .as_ref()
                .map(|_| crate::rpc_transport::enter_heavy_permit_held());
            let outcome =
                process_object_with_auth(obj, &blocking_filters, auth_verdict, Some(client_ip));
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

    let challenge = unauthorized && auth_verdict.should_challenge();
    let mut http_response = build_http_response_body(response, unauthorized, challenge);
    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
    http_response
}

/// Dispatches an exchange REST v1 endpoint directly to `callback` through the
/// full rate-limit, BasicAuth, disabled-method, blocking-pool, and CORS pipeline
/// without requiring `enable_experimental_methods = true` on JSON-RPC `POST /`.
pub(super) async fn dispatch_direct_exchange_call(
    filters: RpcFilters,
    remote: Option<SocketAddr>,
    origin: Option<HeaderValue>,
    auth_header: Option<String>,
    method: &'static str,
    params: Vec<Value>,
    callback: fn(&RpcServer, &[Value]) -> Result<Value, RpcError>,
) -> HttpResponse {
    let client_ip = remote.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |addr| addr.ip());
    let heavy_permit = match acquire_heavy_permit(&filters, is_heavy_rpc_method(method)).await {
        Ok(permit) => permit,
        Err(error) => {
            let mut resp = build_http_response_body(
                Some(RpcResponseBody::Value(error_response(
                    Some(Value::from(1)),
                    error,
                ))),
                false,
                false,
            );
            apply_cors(&mut resp, filters.cors.as_ref(), origin.as_ref());
            return resp;
        }
    };
    let blocking_filters = filters.clone();
    let blocking_auth = auth_header.clone();
    let client_key = crate::client_identity::current_client_key();
    let (response, unauthorized) = run_blocking_job(true, move || {
        let _client_key_guard = crate::client_identity::enter_blocking_client_key(client_key);
        let _heavy_scope = heavy_permit
            .as_ref()
            .map(|_| crate::rpc_transport::enter_heavy_permit_held());
        RPC_REQ_TOTAL.inc();
        let id = Some(Value::from(1));

        if let Some(limiter) = blocking_filters.rate_limiter.as_ref()
            && limiter.check_for_method(client_ip, method).is_blocked()
        {
            RPC_ERR_TOTAL.inc();
            return (
                Some(RpcResponseBody::Value(error_response(
                    id,
                    RpcError::too_many_requests(),
                ))),
                false,
            );
        }

        if let Some(auth) = blocking_filters.auth.as_ref() {
            let header = blocking_auth.as_deref().unwrap_or("").trim();
            if header.is_empty() || !verify_basic_auth(Some(header), auth) {
                RPC_ERR_TOTAL.inc();
                RPC_AUTH_FAILED_TOTAL.inc();
                tracing::warn!(
                    target: "neo::rpc::security",
                    peer = %client_ip,
                    method = %method,
                    has_auth_header = !header.is_empty(),
                    "RPC request rejected: invalid or missing BasicAuth credentials"
                );
                return (
                    Some(RpcResponseBody::Value(error_response(
                        id,
                        RpcError::access_denied(),
                    ))),
                    true,
                );
            }
        }

        let method_key = rpc_method_key(method);
        if blocking_filters.disabled.contains(method_key.as_ref()) {
            RPC_ERR_TOTAL.inc();
            RPC_DISABLED_METHOD_DENIED_TOTAL.inc();
            tracing::warn!(
                target: "neo::rpc::security",
                peer = %client_ip,
                method = %method_key,
                "RPC request rejected: disabled method invoked"
            );
            return (
                Some(RpcResponseBody::Value(error_response(
                    id,
                    RpcError::access_denied(),
                ))),
                false,
            );
        }

        let Some(server_arc) = blocking_filters.server.upgrade() else {
            RPC_ERR_TOTAL.inc();
            return (
                Some(RpcResponseBody::Value(error_response(
                    id,
                    RpcError::internal_server_error(),
                ))),
                false,
            );
        };

        match invoke_rpc_fn(&server_arc, method, |server| callback(server, &params)) {
            Ok(result) => (
                Some(RpcResponseBody::Value(success_response(id, result))),
                false,
            ),
            Err(err) => {
                RPC_ERR_TOTAL.inc();
                (Some(RpcResponseBody::Value(error_response(id, err))), false)
            }
        }
    })
    .await
    .unwrap_or_else(|err| {
        error!(target: "neo::rpc", error = %err, "REST exchange worker task failed");
        (
            Some(RpcResponseBody::Value(error_response(
                None,
                RpcError::internal_server_error(),
            ))),
            false,
        )
    });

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
    let trimmed_first = body.iter().copied().find(|b| !b.is_ascii_whitespace());
    let (heavy_calls, reads_only) = scan_post_methods(&body, filters.max_batch_size);
    let heavy_permit = match acquire_heavy_permit(&filters, heavy_calls > 0).await {
        Ok(permit) => permit,
        Err(error) => {
            // A refused batch stays a single rejection. Only single RPCs need an ID.
            if trimmed_first != Some(b'{') {
                return busy_response(
                    None,
                    &filters,
                    auth_header.as_deref(),
                    client_ip,
                    origin.as_ref(),
                    error,
                );
            }
            let large = body.len() > INLINE_POST_MAX_BYTES;
            let reject = move || {
                busy_response(
                    serde_json::from_slice(body.as_ref()).ok(),
                    &filters,
                    auth_header.as_deref(),
                    client_ip,
                    origin.as_ref(),
                    error,
                )
            };
            if !large {
                return reject();
            }
            return tokio::task::spawn_blocking(reject)
                .await
                .unwrap_or_else(|_| {
                    build_http_response_body(
                        Some(RpcResponseBody::Value(error_response(
                            None,
                            RpcError::internal_server_error(),
                        ))),
                        false,
                        false,
                    )
                });
        }
    };

    // Fast path for small non-batch light RPCs: parse once and run inline on the
    // async worker thread when the handler is verified `inline_safe`. Non-inline
    // parsed objects move straight into `spawn_blocking` without re-parsing.
    let auth_verdict = evaluate_auth(&filters, auth_header.as_deref());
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
                        process_object_with_auth(obj, &filters, auth_verdict, Some(client_ip));
                    (outcome.response, outcome.unauthorized)
                } else {
                    let blocking_filters = filters.clone();
                    let client_key = crate::client_identity::current_client_key();
                    run_blocking_job(is_read_request(&obj), move || {
                        let _client_key_guard =
                            crate::client_identity::enter_blocking_client_key(client_key);
                        let outcome = process_object_with_auth(
                            obj,
                            &blocking_filters,
                            auth_verdict,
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
        let client_key = crate::client_identity::current_client_key();
        // The heavy pre-check skips ordinary light batches and large bodies.
        // For those jobs, sample liveness at dequeue and use the worker's normal
        // JSON parse to decide whether it is safe to skip dispatch.
        let caller = (!reads_only && heavy_calls == 0).then(|| Arc::new(()));
        let waiting = caller.as_ref().map(Arc::downgrade);
        run_blocking_job(reads_only, move || {
            let abandoned = waiting.is_some_and(|weak| weak.strong_count() == 0);
            let _client_key_guard = crate::client_identity::enter_blocking_client_key(client_key);
            let _heavy_scope = heavy_permit
                .as_ref()
                .map(|_| crate::rpc_transport::enter_heavy_permit_held());
            process_body_raw_with_auth(
                &blocking_filters,
                auth_verdict,
                body.as_ref(),
                Some(client_ip),
                abandoned,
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

    let challenge = unauthorized && auth_verdict.should_challenge();
    let mut http_response = build_http_response_body(response, unauthorized, challenge);
    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
    http_response
}

#[derive(Clone, Copy)]
enum AuthVerdict {
    NotConfigured,
    MissingOrEmpty,
    Valid,
    Invalid,
}

impl AuthVerdict {
    #[inline]
    fn should_challenge(self) -> bool {
        matches!(self, Self::MissingOrEmpty | Self::Invalid)
    }
}

fn evaluate_auth(filters: &RpcFilters, auth_header: Option<&str>) -> AuthVerdict {
    let Some(auth) = filters.auth.as_ref().as_ref() else {
        return AuthVerdict::NotConfigured;
    };
    let header = auth_header.unwrap_or("").trim();
    if header.is_empty() {
        return AuthVerdict::MissingOrEmpty;
    }
    if verify_basic_auth(Some(header), auth) {
        AuthVerdict::Valid
    } else {
        AuthVerdict::Invalid
    }
}

/// A `WWW-Authenticate` challenge is only useful when credentials are
/// configured and this request did not present them. A request denied for any
/// other reason (a protected method on a server with no usable credentials)
/// has nothing it could supply, so it is refused without a challenge.
fn should_challenge(filters: &RpcFilters, auth_header: Option<&str>) -> bool {
    evaluate_auth(filters, auth_header).should_challenge()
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
    let auth_verdict = evaluate_auth(&filters, auth_header.as_deref());
    let (response, unauthorized) = if raw_query.len() as u64 > max_query_len {
        rejected_request_raw(&filters, Some(client_ip), RpcError::bad_request())
    } else {
        let parsed_query = query_to_request_value(&raw_query);
        let method = parsed_query
            .as_ref()
            .and_then(|v| v.get("method"))
            .and_then(Value::as_str)
            .map(rpc_method_key);
        let query_is_heavy = method.as_deref().is_some_and(is_heavy_rpc_method);
        // query_to_request_value requires an id.
        let cancel_queued = method.as_deref().is_some_and(is_cancellable_read);
        let heavy_permit = match acquire_heavy_permit(&filters, query_is_heavy).await {
            Ok(permit) => permit,
            Err(error) => {
                return busy_response(
                    parsed_query,
                    &filters,
                    auth_header.as_deref(),
                    client_ip,
                    origin.as_ref(),
                    error,
                );
            }
        };
        let (response, unauthorized) = match parsed_query {
            Some(value) if exceeds_max_depth(&value, MAX_PARAMS_DEPTH) => {
                rejected_request_raw(&filters, Some(client_ip), RpcError::bad_request())
            }
            Some(Value::Object(obj)) => {
                let requires_auth = match (
                    obj.get("method").and_then(Value::as_str),
                    filters.server.upgrade(),
                ) {
                    (Some(method), Some(server)) => {
                        match lookup_rpc_handler(&server, &rpc_method_key(method)) {
                            Ok(handler) => handler.is_some_and(|h| h.descriptor().requires_auth),
                            Err(error) => {
                                return busy_response(
                                    Some(Value::Object(obj)),
                                    &filters,
                                    auth_header.as_deref(),
                                    client_ip,
                                    origin.as_ref(),
                                    error,
                                );
                            }
                        }
                    }
                    _ => false,
                };
                if requires_auth {
                    if let Some(outcome) = charge_standard_rate_limit(&filters, Some(client_ip)) {
                        (outcome.response, outcome.unauthorized)
                    } else {
                        (
                            Some(RpcResponseBody::Value(error_response(
                                obj.get("id").cloned(),
                                RpcError::invalid_request().with_data(
                                    "Authenticated and wallet RPC methods require HTTP POST",
                                ),
                            ))),
                            false,
                        )
                    }
                } else if !query_is_heavy
                    && raw_query.len() <= INLINE_POST_MAX_BYTES
                    && can_execute_object_inline(&obj, &filters)
                {
                    let outcome =
                        process_object_with_auth(obj, &filters, auth_verdict, Some(client_ip));
                    (outcome.response, outcome.unauthorized)
                } else {
                    let blocking_filters = filters.clone();
                    let client_key = crate::client_identity::current_client_key();
                    run_blocking_job(cancel_queued, move || {
                        let _client_key_guard =
                            crate::client_identity::enter_blocking_client_key(client_key);
                        let _heavy_scope = heavy_permit
                            .as_ref()
                            .map(|_| crate::rpc_transport::enter_heavy_permit_held());
                        let outcome = process_object_with_auth(
                            obj,
                            &blocking_filters,
                            auth_verdict,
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
                rejected_request_raw(&filters, Some(client_ip), RpcError::bad_request())
            }
        };
        (response, unauthorized)
    };

    let challenge = unauthorized && auth_verdict.should_challenge();
    let mut http_response = build_http_response_body(response, unauthorized, challenge);
    apply_cors(&mut http_response, filters.cors.as_ref(), origin.as_ref());
    http_response
}

pub(super) fn charge_standard_rate_limit(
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
    let (resp, unauth) = process_body_raw(filters, auth_header, body, client_ip, false);
    (resp.map(RpcResponseBody::into_value), unauth)
}

#[cfg(test)]
fn process_body_raw(
    filters: &RpcFilters,
    auth_header: Option<&str>,
    body: &[u8],
    client_ip: Option<IpAddr>,
    abandoned: bool,
) -> (Option<RpcResponseBody>, bool) {
    let auth_verdict = evaluate_auth(filters, auth_header);
    process_body_raw_with_auth(filters, auth_verdict, body, client_ip, abandoned)
}

fn process_body_raw_with_auth(
    filters: &RpcFilters,
    auth_verdict: AuthVerdict,
    body: &[u8],
    client_ip: Option<IpAddr>,
    abandoned: bool,
) -> (Option<RpcResponseBody>, bool) {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return rejected_request_raw(filters, client_ip, RpcError::bad_request()),
    };
    if exceeds_max_depth(&parsed, MAX_PARAMS_DEPTH) {
        return rejected_request_raw(filters, client_ip, RpcError::bad_request());
    }

    if abandoned {
        let reads_only = match &parsed {
            Value::Object(obj) => is_read_request(obj),
            Value::Array(batch) => {
                !batch.is_empty()
                    && batch
                        .iter()
                        .all(|v| v.as_object().is_some_and(is_read_request))
            }
            _ => false,
        };
        if reads_only {
            return (None, false);
        }
    }
    match parsed {
        Value::Array(entries) => process_array_with_budget_and_auth(
            entries,
            filters,
            auth_verdict,
            client_ip,
            BATCH_MAX_WALL_CLOCK,
            BATCH_MAX_OTHER_HEAVY_CALLS,
            BATCH_MAX_CUMULATIVE_GAS,
        ),
        Value::Object(obj) => {
            let outcome = process_object_with_auth(obj, filters, auth_verdict, client_ip);
            (outcome.response, outcome.unauthorized)
        }
        _ => rejected_request_raw(filters, client_ip, RpcError::invalid_request()),
    }
}

#[cfg(test)]
pub(super) fn process_array_with_budget(
    entries: Vec<Value>,
    filters: &RpcFilters,
    auth_header: Option<&str>,
    client_ip: Option<IpAddr>,
    max_wall_clock: Duration,
    max_other_heavy_calls: usize,
    max_cumulative_gas: i64,
) -> (Option<RpcResponseBody>, bool) {
    let auth_verdict = evaluate_auth(filters, auth_header);
    process_array_with_budget_and_auth(
        entries,
        filters,
        auth_verdict,
        client_ip,
        max_wall_clock,
        max_other_heavy_calls,
        max_cumulative_gas,
    )
}

fn process_array_with_budget_and_auth(
    entries: Vec<Value>,
    filters: &RpcFilters,
    auth_verdict: AuthVerdict,
    client_ip: Option<IpAddr>,
    max_wall_clock: Duration,
    max_other_heavy_calls: usize,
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
            RpcError::invalid_request().with_data(format!(
                "Batch size exceeds the maximum of {}.",
                filters.max_batch_size
            )),
        );
    }

    let mut budget = BatchBudget::new(max_wall_clock, max_other_heavy_calls, max_cumulative_gas);
    let mut responses: Vec<RpcResponseBody> = Vec::with_capacity(entries.len());
    let mut unauthorized = false;
    let mut has_raw = false;
    for entry in entries {
        match entry {
            Value::Object(mut obj) => {
                if budget.is_exhausted()
                    && let Some(id) = obj.remove("id")
                {
                    RPC_ERR_TOTAL.inc();
                    responses.push(RpcResponseBody::Value(error_response(
                        Some(id),
                        RpcError::new(-32000, "Batch execution budget exceeded", None),
                    )));
                    continue;
                }
                let heavy = obj
                    .get("method")
                    .and_then(Value::as_str)
                    .and_then(|m| heavy_rpc_kind(&rpc_method_key(m)));
                let outcome = process_object_with_auth(obj, filters, auth_verdict, client_ip);
                unauthorized |= outcome.unauthorized;
                if let Some(response) = outcome.response {
                    if let Some(kind) = heavy {
                        budget.record_response(kind, &response);
                    }
                    has_raw |= matches!(response, RpcResponseBody::Raw(_));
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
        // Brackets and n - 1 commas cost n + 1 bytes. Mixed batches keep the
        // existing estimate so no Value needs serializing just to find its size.
        let exact_len = responses
            .iter()
            .try_fold(responses.len() + 1, |len, body| match body {
                RpcResponseBody::Raw(bytes) => len.checked_add(bytes.len()),
                RpcResponseBody::Value(_) => None,
            });
        let mut out = Vec::with_capacity(exact_len.unwrap_or(responses.len() * 64 + 2));
        out.push(b'[');
        for (i, entry) in responses.into_iter().enumerate() {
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

fn process_object_with_auth(
    obj: Map<String, Value>,
    filters: &RpcFilters,
    auth_verdict: AuthVerdict,
    client_ip: Option<IpAddr>,
) -> RequestOutcome {
    let has_id = obj.contains_key("id");
    let outcome = process_request_with_auth(obj, filters, auth_verdict, client_ip, None);
    if has_id {
        outcome
    } else {
        outcome.without_response()
    }
}

fn process_request_with_auth(
    mut obj: Map<String, Value>,
    filters: &RpcFilters,
    auth_verdict: AuthVerdict,
    client_ip: Option<IpAddr>,
    preflight_error: Option<RpcError>,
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

    let authenticated: Option<&BasicAuth> = match auth_verdict {
        AuthVerdict::NotConfigured => None,
        AuthVerdict::Valid => filters.auth.as_ref().as_ref(),
        AuthVerdict::MissingOrEmpty | AuthVerdict::Invalid => {
            RPC_ERR_TOTAL.inc();
            RPC_AUTH_FAILED_TOTAL.inc();
            // A19: wrong credentials must also challenge with HTTP 401, not 200 + JSON.
            return RequestOutcome::error(error_response(id, RpcError::access_denied()), true);
        }
    };

    if let Some(err) = preflight_error {
        RPC_ERR_TOTAL.inc();
        return RequestOutcome::error(error_response(id, err), false);
    }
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

    // Neo v3.11.6 ignores POST objects without an id. Keep admission, method
    // charging and authentication above. An explicit null id is a real call.
    if id.is_none() {
        return RequestOutcome {
            response: None,
            unauthorized: false,
        };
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
    let method_key = rpc_method_key(method);
    if disabled.contains(method_key.as_ref()) {
        RPC_DISABLED_METHOD_DENIED_TOTAL.inc();
        let client_ip =
            crate::client_identity::current_client_key().unwrap_or_else(|| "local".to_string());
        tracing::warn!(
            target: "neo::rpc::security",
            peer = %client_ip,
            method = %method_key,
            "RPC request rejected: disabled method invoked"
        );
        return Err(RpcError::access_denied());
    }

    let Some(server_arc) = server.upgrade() else {
        return Err(RpcError::internal_server_error());
    };

    let Some(handler) = lookup_rpc_handler(&server_arc, &method_key)? else {
        return Err(RpcError::method_not_found()
            .with_data(crate::rpc_helpers::preview_text(method).into_owned()));
    };

    Ok((server_arc, handler))
}

fn lookup_rpc_handler(
    server_arc: &Arc<RwLock<RpcServer>>,
    method_key: &str,
) -> Result<Option<Arc<RpcHandler>>, RpcError> {
    let server_guard = server_arc.try_read().ok_or_else(server_busy_error)?;
    let guard = server_guard.handlers_guard();
    Ok(guard.get(method_key).cloned())
}

pub(crate) fn invoke_rpc_handler(
    server_arc: &Arc<RwLock<RpcServer>>,
    handler: Arc<RpcHandler>,
    method: &str,
    params: &[Value],
) -> Result<Value, RpcError> {
    let callback = handler.callback();
    invoke_rpc_fn(server_arc, method, |server| (callback)(server, params))
}

fn invoke_rpc_raw_callback(
    server_arc: &Arc<RwLock<RpcServer>>,
    callback: Arc<crate::rpc_server::RpcRawCallback>,
    method: &str,
    params: &[Value],
) -> Result<Vec<u8>, RpcError> {
    invoke_rpc_fn(server_arc, method, |server| (callback)(server, params))
}

fn invoke_rpc_fn<T>(
    server_arc: &Arc<RwLock<RpcServer>>,
    method: &str,
    call: impl FnOnce(&RpcServer) -> Result<T, crate::rpc_error::RpcError>,
) -> Result<T, RpcError> {
    let server = server_arc.try_read().ok_or_else(server_busy_error)?;
    let method_key = rpc_method_key(method);
    if (matches!(method_key.as_ref(), "findstates" | "traverseiterator")
        || method_key.starts_with("experimental_debugtrace")
        || method_key.starts_with("debugtrace"))
        && server.is_emergency_shed_expensive()
    {
        return Err(RpcError::with_code(
            -32000,
            "Server busy: method temporarily shed by autonomous SRE protection",
        ));
    }
    let _heavy_guard =
        if is_heavy_rpc_method(&method_key) && !crate::rpc_transport::heavy_permit_held() {
            let limiter = server.heavy_rpc_limiter();
            Some(limiter.try_acquire().ok_or_else(heavy_rpc_busy_error)?)
        } else {
            None
        };
    let policy = server.settings().exception_policy;
    let call_result = panic::catch_unwind(AssertUnwindSafe(|| call(&server)));
    drop(server); // StopPlugin may need the write lock after a panic.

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
    if id.is_empty() || method.is_empty() || params_raw.is_empty() {
        return None;
    }
    let params_value = parse_query_params(&params_raw)?;

    let mut obj = Map::new();
    if let Some(jsonrpc) = query.jsonrpc
        && !jsonrpc.is_empty()
    {
        obj.insert("jsonrpc".to_string(), Value::String(jsonrpc));
    }
    obj.insert("id".to_string(), Value::String(id));
    obj.insert("method".to_string(), Value::String(method));
    obj.insert("params".to_string(), params_value);
    Some(Value::Object(obj))
}

fn parse_query_params(input: &str) -> Option<Value> {
    Base64::try_decode(input)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .or_else(|| serde_json::from_str::<Value>(input).ok())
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

#[cfg(test)]
mod heavy_method_tests {
    use super::*;

    #[test]
    fn nep11_properties_methods_are_gated_as_heavy() {
        for method in [
            "getnep11properties",
            "getnep11propertiesbycontracthashtokenid",
        ] {
            assert!(
                is_heavy_rpc_method(method),
                "{method} must require a HeavyCallLimiter permit"
            );
            let body = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":[]}}"#);
            assert!(
                body_contains_heavy_method_hint(body.as_bytes()),
                "{method} must trigger body_contains_heavy_method_hint"
            );
        }
    }

    #[test]
    fn get_query_empty_and_non_array_params() {
        assert!(
            query_to_request_value("jsonrpc=2.0&id=&method=getblockcount&params=%5B%5D").is_none()
        );
        assert!(query_to_request_value("jsonrpc=2.0&id=1&method=&params=%5B%5D").is_none());
        assert!(query_to_request_value("jsonrpc=2.0&id=1&method=getblockcount&params=").is_none());
        assert!(query_to_request_value("jsonrpc=2.0&id=1&method=getblockcount").is_none());
        assert!(
            query_to_request_value("jsonrpc=2.0&id=1&method=getblockcount&params=notjson")
                .is_none()
        );

        let non_array =
            query_to_request_value("jsonrpc=2.0&id=7&method=getblockcount&params=123").unwrap();
        assert_eq!(non_array["id"], "7");
        assert_eq!(non_array["params"], serde_json::json!(123));

        let valid =
            query_to_request_value("jsonrpc=&id=7&method=getblockcount&params=W10=").unwrap();
        assert!(valid.get("jsonrpc").is_none());
        assert_eq!(valid["params"], serde_json::json!([]));
    }
}
