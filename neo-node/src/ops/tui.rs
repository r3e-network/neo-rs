//! Lightweight terminal status dashboard (`neo-node tui`) over JSON-RPC.
//!
//! Renders live height, peer count, mempool depth, state-root watermark, and
//! client user-agent using pure ANSI escape sequences with zero extra TUI
//! crate dependencies. Supports `--once` for scriptable SSH/tmux snapshots.

use anyhow::{Context, Result};
use bytes::Bytes;
use serde_json::Value;
use std::time::Duration;

pub(crate) mod version;

/// Snapshot fetched from a running Neo N3 JSON-RPC endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NodeStatusSnapshot {
    pub(crate) user_agent: Option<String>,
    pub(crate) network: Option<u32>,
    pub(crate) block_count: Option<u32>,
    pub(crate) peer_count: Option<u64>,
    pub(crate) mempool_size: Option<usize>,
    pub(crate) deferred_relay_count: Option<u64>,
    pub(crate) local_root_index: Option<u32>,
    pub(crate) validated_root_index: Option<u32>,
    pub(crate) errors: Vec<String>,
}

fn sanitize_terminal_field(raw: &str) -> String {
    const MAX_DISPLAY_CHARS: usize = 256;
    raw.chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_DISPLAY_CHARS)
        .collect()
}

/// Formats one human-readable dashboard frame without requiring an interactive TTY.
#[must_use]
pub(crate) fn render_dashboard_frame(rpc_url: &str, snap: &NodeStatusSnapshot) -> String {
    fn number(value: Option<impl std::fmt::Display>) -> String {
        value.map_or_else(|| "n/a".to_string(), |n| n.to_string())
    }
    let lag = |upper: Option<u32>, lower: Option<u32>| match (upper, lower) {
        (Some(a), Some(b)) => format!(" (lag={})", number(a.checked_sub(b))),
        _ => String::new(),
    };
    // The native count saturates at u32::MAX for the last two possible tips.
    let tip = snap
        .block_count
        .filter(|&count| count != u32::MAX)
        .and_then(|count| count.checked_sub(1));
    let local_lag = lag(tip, snap.local_root_index);
    let val_lag = lag(snap.local_root_index, snap.validated_root_index);
    let network = snap
        .network
        .map_or_else(|| "n/a".to_string(), |n| format!("0x{n:08x}"));
    let safe_url = sanitize_terminal_field(rpc_url);
    let safe_ua = snap
        .user_agent
        .as_deref()
        .map_or_else(|| "n/a".to_string(), sanitize_terminal_field);
    let mut out = String::new();
    out.push_str("=== Neo-RS Node Dashboard ===\n");
    out.push_str(&format!("RPC Endpoint    : {safe_url}\n"));
    out.push_str(&format!("User Agent      : {safe_ua}\n"));
    out.push_str(&format!("Network Magic   : {network}\n"));
    out.push_str(&format!(
        "Chain Tip       : {} (count={})\n",
        number(tip),
        number(snap.block_count)
    ));
    out.push_str(&format!("Connected Peers : {}\n", number(snap.peer_count)));
    out.push_str(&format!(
        "Mempool Size    : {}\n",
        number(snap.mempool_size)
    ));
    if let Some(deferred) = snap.deferred_relay_count {
        out.push_str(&format!("Deferred Relay  : {deferred}\n"));
    }
    out.push_str(&format!(
        "StateRoot Local : {}{local_lag}\n",
        number(snap.local_root_index)
    ));
    out.push_str(&format!(
        "StateRoot Valid : {}{val_lag}\n",
        number(snap.validated_root_index)
    ));
    if !snap.errors.is_empty() {
        let safe_errors: Vec<String> = snap
            .errors
            .iter()
            .map(|e| sanitize_terminal_field(e))
            .collect();
        out.push_str(&format!("Warnings        : {}\n", safe_errors.join("; ")));
    }
    out
}

/// Limit concurrent dashboard and stdio status bodies independently of the hash list.
pub(crate) const MAX_STATUS_RESPONSE_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_POOL_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

const fn rpc_request_id() -> u32 {
    1
}

// A derived serde struct also accepts a positional sequence. RPC envelopes
// and verbose pool replies must be objects, never arrays with matching arity.
pub(crate) struct RpcObject<T>(pub(crate) T);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for RpcObject<T> {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = RpcObject<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an RPC object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(RpcObject)
            }
        }
        de.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

// Validate each entry without allocating a String for every hash.
struct HashEntry;
impl<'de> serde::Deserialize<'de> for HashEntry {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct NonEmpty;
        impl serde::de::Visitor<'_> for NonEmpty {
            type Value = HashEntry;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a nonempty transaction hash string")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<HashEntry, E> {
                if value.trim().is_empty() {
                    return Err(E::custom("empty transaction hash"));
                }
                Ok(HashEntry)
            }
        }
        de.deserialize_str(NonEmpty)
    }
}

pub(crate) fn count_items<'de, D: serde::Deserializer<'de>>(de: D) -> Result<usize, D::Error> {
    struct Count;
    impl<'de> serde::de::Visitor<'de> for Count {
        type Value = usize;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a transaction hash array")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
            let mut count = 0;
            while seq.next_element::<HashEntry>()?.is_some() {
                count += 1;
            }
            Ok(count)
        }
    }
    de.deserialize_seq(Count)
}

#[derive(serde::Deserialize)]
struct RpcSnapshot<T> {
    #[serde(default, rename = "jsonrpc", deserialize_with = "check_version")]
    _version: (),
    // Some compatible adapters omit the response id. Explicit nulls,
    // wrong types, mismatches and replies containing errors are unusable.
    #[serde(default = "rpc_request_id")]
    id: u32,
    result: T,
    #[serde(default, rename = "error", deserialize_with = "reject_error")]
    _error: (),
}

fn check_version<'de, D: serde::Deserializer<'de>>(de: D) -> Result<(), D::Error> {
    let version: String = serde::Deserialize::deserialize(de)?;
    if version != "2.0" {
        return Err(serde::de::Error::custom("mismatched JSON-RPC version"));
    }
    Ok(())
}

fn reject_error<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom("RPC returned an error"))
}

pub(crate) fn decode_snapshot<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let RpcObject(reply): RpcObject<RpcSnapshot<T>> = serde_json::from_slice(bytes).ok()?;
    (reply.id == rpc_request_id()).then_some(reply.result)
}

async fn rpc_call(client: &reqwest::Client, url: &str, method: &str) -> Result<Value> {
    let raw = read_rpc_body(client, url, method, &[], MAX_STATUS_RESPONSE_BYTES).await?;
    decode_rpc_reply(&raw, method)
}

fn decode_rpc_reply(raw: &[u8], method: &str) -> Result<Value> {
    let mut payload = if method == "getversion" {
        version::decode_reply(raw)
    } else {
        serde_json::from_slice(raw)
    }
    .with_context(|| format!("{method} JSON decode failed"))?;
    if payload
        .get("jsonrpc")
        .is_some_and(|version| version != "2.0")
    {
        anyhow::bail!("{method}: mismatched JSON-RPC version");
    }
    if let Some(id) = payload.get("id")
        && id != rpc_request_id()
    {
        anyhow::bail!("{method}: mismatched JSON-RPC response id");
    }
    if let Some(err) = payload.get("error") {
        anyhow::bail!("{method}: {err}");
    }
    payload
        .get_mut("result")
        .map(Value::take)
        .with_context(|| format!("{method}: missing result"))
}

#[derive(serde::Serialize)]
struct RpcRequest<'a> {
    jsonrpc: &'static str,
    id: u32,
    method: &'a str,
    params: &'a [Value],
}

pub(crate) async fn read_rpc_body(
    client: &reqwest::Client,
    url: &str,
    method: &str,
    params: &[Value],
    limit: usize,
) -> Result<Bytes> {
    let body = RpcRequest {
        jsonrpc: "2.0",
        id: rpc_request_id(),
        method,
        params,
    };
    let resp = client
        .post(url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("{method} request failed"))?;
    collect_rpc_body(resp, method, limit).await
}

async fn collect_rpc_body(
    mut resp: reqwest::Response,
    method: &str,
    limit: usize,
) -> Result<Bytes> {
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("{method}: HTTP {status}");
    }
    let declared = resp.content_length();
    if declared.is_some_and(|len| len > limit as u64) {
        anyhow::bail!("{method}: response exceeds {limit} bytes");
    }
    // Do not reserve on a length hint alone. Most replies need only the
    // first Bytes, but we must still read to EOF to catch errors or extra data.
    let bound = declared.map_or(limit, |n| n as usize);
    let mut first = None;
    let mut raw = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("{method} response read failed"))?
    {
        if chunk.is_empty() {
            continue;
        }
        let len = first.as_ref().map_or(raw.len(), Bytes::len);
        let total = len.saturating_add(chunk.len());
        if total > limit {
            anyhow::bail!("{method}: response exceeds {limit} bytes");
        }
        if len == 0 {
            first = Some(chunk);
            continue;
        }
        if total > raw.capacity() {
            // A stale size hint must not force a reallocation on every chunk.
            let ceiling = if total > bound { limit } else { bound };
            let next = raw.capacity().saturating_mul(2).clamp(total, ceiling);
            raw.reserve_exact(next - raw.len());
        }
        if let Some(initial) = first.take() {
            raw.extend_from_slice(&initial);
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(first.unwrap_or_else(|| raw.into()))
}

/// Collects a single [`NodeStatusSnapshot`] from `rpc_url`.
pub(crate) async fn fetch_snapshot(client: &reqwest::Client, rpc_url: &str) -> NodeStatusSnapshot {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let read = |method: &'static str| async move {
        tokio::time::timeout_at(deadline, rpc_call(client, rpc_url, method))
            .await
            .with_context(|| format!("{method}: frame deadline exceeded"))?
    };
    // getrawmempool([]) is the verified list only. Never convert a missing
    // or malformed response to a zero count.
    let verified = async {
        #[derive(serde::Deserialize)]
        struct Count(#[serde(deserialize_with = "count_items")] usize);
        let body = read_rpc_body(
            client,
            rpc_url,
            "getrawmempool",
            &[],
            MAX_POOL_RESPONSE_BYTES,
        );
        let raw = tokio::time::timeout_at(deadline, body)
            .await
            .context("getrawmempool: frame deadline exceeded")??;
        let Count(count) = decode_snapshot(&raw).context("getrawmempool: invalid verified list")?;
        Ok::<_, anyhow::Error>(count)
    };
    // These six futures belong to this frame. Dropping it cancels every read.
    let (version, blocks, peers, pool, roots, deferred) = tokio::join!(
        read("getversion"),
        read("getblockcount"),
        read("getconnectioncount"),
        verified,
        read("getstateheight"),
        read("getdeferredtransactioncount"),
    );
    let mut snap = NodeStatusSnapshot::default();
    let as_u32 = |v: &Value| u32::try_from(v.as_u64()?).ok();
    match version {
        Ok(mut v) => {
            snap.user_agent = version::take_user_agent(&mut v);
            snap.network = v
                .get("protocol")
                .and_then(|p| p.get("network"))
                .or_else(|| v.get("network"))
                .and_then(as_u32);
        }
        Err(e) => snap.errors.push(e.to_string()),
    }
    match blocks {
        Ok(v) => snap.block_count = as_u32(&v),
        Err(e) => snap.errors.push(e.to_string()),
    }
    match peers {
        Ok(v) => snap.peer_count = v.as_u64(),
        Err(e) => snap.errors.push(e.to_string()),
    }
    match pool {
        Ok(count) => snap.mempool_size = Some(count),
        Err(e) => snap.errors.push(e.to_string()),
    }
    match roots {
        Ok(v) => {
            snap.local_root_index = v.get("localrootindex").and_then(as_u32);
            snap.validated_root_index = v.get("validatedrootindex").and_then(as_u32);
        }
        Err(_) => {
            // StateService may be disabled on non-state nodes; omit from warnings.
        }
    }
    if let Ok(v) = deferred {
        snap.deferred_relay_count = v.as_u64();
    }
    snap
}

/// Runs the terminal status dashboard until Ctrl-C (or exits after one frame when `once`).
pub(crate) async fn run_tui(rpc_url: &str, interval_ms: u64, once: bool) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(FRAME_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .context("failed to build HTTP client for neo-node tui")?;
    let interval = Duration::from_millis(interval_ms.max(200));

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    loop {
        let snap = tokio::select! {
            _ = &mut shutdown => return Ok(()),
            snap = fetch_snapshot(&client, rpc_url) => snap,
        };
        let frame = render_dashboard_frame(rpc_url, &snap);
        if once {
            print!("{frame}");
            return Ok(());
        }
        print!("\x1b[2J\x1b[H{frame}");
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_dashboard_frame_handles_populated_and_partial_snapshots() {
        let full = NodeStatusSnapshot {
            user_agent: Some("/neo-rs:1.0.0/".to_string()),
            network: Some(860_833_102),
            block_count: Some(101),
            peer_count: Some(12),
            mempool_size: Some(7),
            deferred_relay_count: Some(3),
            local_root_index: Some(98),
            validated_root_index: Some(95),
            errors: Vec::new(),
        };
        let rendered = render_dashboard_frame("http://127.0.0.1:10332", &full);
        assert!(rendered.contains("Chain Tip       : 100 (count=101)"));
        assert!(rendered.contains("Connected Peers : 12"));
        assert!(rendered.contains("Mempool Size    : 7"));
        assert!(rendered.contains("Deferred Relay  : 3"));
        assert!(rendered.contains("StateRoot Local : 98 (lag=2)"));
        assert!(rendered.contains("StateRoot Valid : 95 (lag=3)"));

        let empty = NodeStatusSnapshot::default();
        let fallback = render_dashboard_frame("http://127.0.0.1:10332", &empty);
        assert!(fallback.contains("Chain Tip       : n/a (count=n/a)"));
        assert!(fallback.contains("StateRoot Valid : n/a"));
    }

    #[tokio::test]
    async fn tui_keeps_only_bounded_indices_and_real_lags() {
        use axum::{Json, Router, extract::Path, routing::post};
        let app = Router::new().route(
            "/{case}",
            post(
                |Path(case): Path<String>, Json(req): Json<Value>| async move {
                    let over = u64::from(u32::MAX) + 1;
                    let (count, local, validated) = match case.as_str() {
                        "reversed" => (101, 97, 99),
                        "ahead" => (101, 101, 100),
                        "over" => (over, over, over),
                        "zero" => (0, 0, 0),
                        "max" => (over - 1, over - 1, over - 1),
                        "below-max" => (over - 2, over - 3, over - 3),
                        _ => (1, 0, 0),
                    };
                    let result = match req["method"].as_str().unwrap() {
                        "getblockcount" => json!(count),
                        "getstateheight" => {
                            json!({"localrootindex":local,"validatedrootindex":validated})
                        }
                        "getrawmempool" => json!([]),
                        _ => json!(0),
                    };
                    Json(json!({"jsonrpc":"2.0", "id":req["id"], "result":result}))
                },
            ),
        );
        let (url, task) = mock_rpc(app).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (case, tip, local, valid) in [
            ("reversed", "100 (count=101)", "97 (lag=3)", "99 (lag=n/a)"),
            ("ahead", "100 (count=101)", "101 (lag=n/a)", "100 (lag=1)"),
            ("over", "n/a (count=n/a)", "n/a", "n/a"),
            (
                "max",
                "n/a (count=4294967295)",
                "4294967295",
                "4294967295 (lag=0)",
            ),
            (
                "below-max",
                "4294967293 (count=4294967294)",
                "4294967293 (lag=0)",
                "4294967293 (lag=0)",
            ),
            ("zero", "n/a (count=0)", "0", "0 (lag=0)"),
            ("genesis", "0 (count=1)", "0 (lag=0)", "0 (lag=0)"),
        ] {
            let snapshot = fetch_snapshot(&client, &format!("{url}/{case}")).await;
            let frame = render_dashboard_frame(&url, &snapshot);
            assert!(
                frame.contains(&format!("Chain Tip       : {tip}\n")),
                "{frame}"
            );
            assert!(
                frame.contains(&format!("StateRoot Local : {local}\n")),
                "{frame}"
            );
            assert!(
                frame.contains(&format!("StateRoot Valid : {valid}\n")),
                "{frame}"
            );
        }
        task.abort();
    }

    async fn mock_rpc(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mock = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let service = hyper_util::service::TowerToHyperService::new(app.clone());
                tokio::spawn(async move {
                    let stream = hyper_util::rt::TokioIo::new(socket);
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(stream, service)
                        .await;
                });
            }
        });
        (url, mock)
    }

    #[tokio::test]
    async fn rpc_requests_keep_wire_bytes_and_missing_result_error() {
        use axum::{Router, routing::post};

        let echo = Router::new().route("/", post(|body: Bytes| async move { body }));
        let (url, task) = mock_rpc(echo).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for params in [vec![], vec![json!(true)]] {
            let method = "getrawmempool";
            let expected = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
            let body = read_rpc_body(&client, &url, method, &params, MAX_POOL_RESPONSE_BYTES)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), serde_json::to_vec(&expected).unwrap());
        }
        // An echoed request has the right id and version but no result.
        let error = rpc_call(&client, &url, "getblockcount").await.unwrap_err();
        assert_eq!(error.to_string(), "getblockcount: missing result");
        task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tui_one_frame_preserves_completed_fields_during_slow_reads() {
        use axum::{Json, Router, routing::post};
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = calls.clone();
        let app = Router::new().route(
            "/",
            post(move |Json(request): Json<Value>| {
                let calls = observed.clone();
                async move {
                    let name = request["method"].as_str().unwrap();
                    assert_eq!(request["params"], json!([]));
                    let second = {
                        let mut calls = calls.lock().unwrap();
                        calls.push(name.to_owned());
                        calls.len() > 6
                    };
                    if second {
                        return match name {
                            "getconnectioncount" => {
                                Json(json!({"jsonrpc":"1.0","id":1,"result":42}))
                            }
                            "getrawmempool" => Json(json!({"id":1,"result":[null,{}]})),
                            _ => Json(json!({"result":1})),
                        };
                    }
                    let result = match name {
                        "getblockcount" => json!(43),
                        "getrawmempool" => json!(["first", "second"]),
                        "getdeferredtransactioncount" => json!(7),
                        "getconnectioncount" | "getversion" | "getstateheight" => {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            json!(0)
                        }
                        _ => panic!("bad method {name}"),
                    };
                    Json(json!({"jsonrpc":"2.0","id":1,"result":result}))
                }
            }),
        );
        let (url, mock) = mock_rpc(app).await;
        let timeout = Duration::from_millis(250);
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(timeout)
            .build()
            .unwrap();
        let start = tokio::time::Instant::now();
        let snap = fetch_snapshot(&client, &url).await;
        let elapsed = start.elapsed();
        assert_eq!(calls.lock().unwrap().len(), 6);
        assert_eq!(snap.block_count, Some(43));
        assert_eq!(snap.mempool_size, Some(2));
        assert_eq!(snap.deferred_relay_count, Some(7));
        assert!(snap.peer_count.is_none());
        assert!(snap.local_root_index.is_none());
        assert_eq!(snap.errors.len(), 2);
        eprintln!("three slow reads, per-request deadline {timeout:?}, frame {elapsed:?}");
        assert!(
            elapsed < timeout * 2,
            "serialized timeouts took {elapsed:?}"
        );
        let second = fetch_snapshot(&client, &url).await;
        mock.abort();
        assert_eq!(calls.lock().unwrap().len(), 12);
        assert_eq!(second.block_count, Some(1));
        assert!(second.peer_count.is_none());
        assert!(second.mempool_size.is_none());
        assert_eq!(second.errors.len(), 2);
    }

    #[tokio::test]
    async fn rpc_body_reuses_one_chunk_and_waits_for_eof() {
        use futures::{StreamExt, stream};
        use std::io;

        let response = |body| reqwest::Response::from(axum::http::Response::new(body));
        let from_parts = |parts: Vec<io::Result<Bytes>>| {
            response(reqwest::Body::wrap_stream(stream::iter(parts)))
        };
        let payload = Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"result":7}"#);
        for reply in [
            response(reqwest::Body::from(payload.clone())),
            from_parts(vec![
                Ok(Bytes::new()),
                Ok(payload.clone()),
                Ok(Bytes::new()),
            ]),
        ] {
            let out = collect_rpc_body(reply, "read", payload.len())
                .await
                .unwrap();
            assert_eq!(out.as_ptr(), payload.as_ptr());
            assert_eq!(decode_snapshot::<u32>(&out), Some(7));
        }
        let empty = collect_rpc_body(from_parts(vec![]), "read", 0)
            .await
            .unwrap();
        assert!(empty.is_empty());

        let parts = (0..payload.len())
            .map(|i| Ok(payload.slice(i..=i)))
            .collect();
        let out = collect_rpc_body(from_parts(parts), "read", payload.len())
            .await
            .unwrap();
        assert_eq!(out, payload);

        let fail = from_parts(vec![Ok(payload.clone()), Err(io::Error::other("cut"))]);
        assert_eq!(
            collect_rpc_body(fail, "read", payload.len())
                .await
                .unwrap_err()
                .to_string(),
            "read response read failed"
        );

        // A complete-looking first chunk must not bypass cancellation or the limit.
        let stalled = stream::iter([Ok::<_, io::Error>(payload)]).chain(stream::pending());
        let reply = response(reqwest::Body::wrap_stream(stalled));
        let mut request = Box::pin(collect_rpc_body(reply, "read", MAX_POOL_RESPONSE_BYTES));
        assert!(futures::poll!(&mut request).is_pending());
    }

    #[tokio::test]
    async fn rpc_body_limit_checks_chunked_and_declared_lengths_and_recovers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for body in [
                "Content-Length: 5\r\n\r\nabcde",
                "Transfer-Encoding: chunked\r\n\r\n2\r\nab\r\n3\r\ncde\r\n0\r\n\r\n",
                "Content-Length: 4\r\n\r\nab",
                "Content-Length: 0\r\n\r\n",
                "Transfer-Encoding: chunked\r\n\r\n2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n",
                "Content-Length: 3\r\n\r\nabc",
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 1024]).await.unwrap();
                let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{body}");
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let read = || read_rpc_body(&client, &url, "getblockcount", &[], 4);
        for _ in 0..2 {
            assert!(
                read()
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("exceeds 4 bytes")
            );
        }
        assert!(
            read()
                .await
                .unwrap_err()
                .to_string()
                .contains("response read failed")
        );
        assert!(read().await.unwrap().is_empty());
        assert_eq!(read().await.unwrap().as_ref(), b"abcd");
        assert_eq!(read().await.unwrap().as_ref(), b"abc");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rpc_call_rejects_non_2xx_and_preserves_valid_result() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            async fn read_req(sock: &mut tokio::net::TcpStream) {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while let Ok(n) = sock.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + cl {
                            break;
                        }
                    }
                }
            }
            let (mut s1, _) = listener.accept().await.expect("accept 1");
            read_req(&mut s1).await;
            let _ = s1
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;

            let (mut s2, _) = listener.accept().await.expect("accept 2");
            read_req(&mut s2).await;
            let body = r#"{"jsonrpc":"2.0","id":1,"result":42}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s2.write_all(resp.as_bytes()).await;
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("client");
        let url = format!("http://{addr}/");
        let err = rpc_call(&client, &url, "getblockcount")
            .await
            .expect_err("503 must fail");
        assert!(err.to_string().contains("503"), "unexpected err: {err}");
        let ok = rpc_call(&client, &url, "getblockcount")
            .await
            .expect("200 must succeed");
        assert_eq!(ok, json!(42));
        srv.await.expect("join server");
    }
}
