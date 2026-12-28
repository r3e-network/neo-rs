//! Model Context Protocol (MCP) `stdio` transport (`neo-node mcp`).
//!
//! `--rpc` combines read-only node snapshots with local utilities.
//! `--agent-url` forwards MCP requests to a separately authorized local listener.
#![forbid(unsafe_code)]

mod agent;
#[cfg(feature = "admin")]
pub(crate) mod bootstrap;
pub(crate) use agent::run_agent_stdio;

use crate::ops::tui::{
    MAX_POOL_RESPONSE_BYTES, MAX_STATUS_RESPONSE_BYTES, RpcObject, count_items, decode_snapshot,
    read_rpc_body,
    version::{VersionResult, take_user_agent},
};
use anyhow::{Context, Result};
use neo_rpc_server::mcp::{McpChainReader, McpRequest, McpResponse, handle_mcp_request};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::time::Duration;

/// Hard maximum byte length of a single incoming MCP `stdio` JSON-RPC line (1 MiB).
pub(crate) const MAX_MCP_STDIO_LINE_BYTES: usize = 1024 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// The RPCs required for each read-only MCP request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotRequest {
    Initialize,
    BlockCount,
    NodeStatus,
}

#[derive(Debug, Default)]
pub(crate) struct SnapshotMcpReader {
    version: Option<String>,
    network_magic: Option<u32>,
    block_count: u32,
    peer_count: Option<usize>,
    mempool_counts: Option<(usize, usize)>,
    local_root_index: Option<u32>,
    validated_root_index: Option<u32>,
}

#[derive(serde::Deserialize)]
struct PoolCounts {
    #[serde(deserialize_with = "count_items")]
    verified: usize,
    #[serde(deserialize_with = "count_items")]
    unverified: usize,
}

struct SnapshotRpc<'a> {
    client: &'a reqwest::Client,
    url: &'a str,
    deadline: tokio::time::Instant,
}

impl SnapshotRpc<'_> {
    async fn version(&self) -> Option<Value> {
        self.read::<VersionResult>("getversion").await.map(|v| v.0)
    }

    async fn read<T: serde::de::DeserializeOwned>(&self, method: &str) -> Option<T> {
        let (params, limit): (&[Value], _) = if method == "getrawmempool" {
            (&[Value::Bool(true)], MAX_POOL_RESPONSE_BYTES)
        } else {
            (&[], MAX_STATUS_RESPONSE_BYTES)
        };
        let body = read_rpc_body(self.client, self.url, method, params, limit);
        let raw = tokio::time::timeout_at(self.deadline, body)
            .await
            .ok()?
            .ok()?;
        decode_snapshot(&raw)
    }
}

impl SnapshotMcpReader {
    fn observe_version(&mut self, version: Option<Value>) {
        let mut version = version.unwrap_or_default();
        self.version = take_user_agent(&mut version).filter(|s| !s.is_empty());
        self.network_magic = version["protocol"]["network"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok());
    }

    async fn fetch(client: &reqwest::Client, url: &str, request: SnapshotRequest) -> Self {
        let mut snapshot = Self::default();
        // Bound the entire request, including optional status reads, to a single RPC deadline.
        let rpc = SnapshotRpc {
            client,
            url,
            deadline: tokio::time::Instant::now() + RPC_TIMEOUT,
        };
        if request == SnapshotRequest::Initialize {
            snapshot.observe_version(rpc.version().await);
            return snapshot;
        }
        snapshot.block_count = rpc.read("getblockcount").await.unwrap_or(0);
        if request == SnapshotRequest::BlockCount || snapshot.block_count == 0 {
            return snapshot;
        }

        let (version, peers, pool, roots) = tokio::join!(
            rpc.version(),
            rpc.read("getconnectioncount"),
            rpc.read::<RpcObject<PoolCounts>>("getrawmempool"),
            rpc.read::<Value>("getstateheight"),
        );
        snapshot.observe_version(version);
        snapshot.peer_count = peers;
        // A non-verbose response only lists verified hashes. Missing evidence is unknown.
        snapshot.mempool_counts =
            pool.map(|RpcObject(counts)| (counts.verified, counts.unverified));
        let as_u32 = |value: &Value| u32::try_from(value.as_u64()?).ok();
        if let Some(roots) = roots {
            snapshot.local_root_index = roots.get("localrootindex").and_then(as_u32);
            snapshot.validated_root_index = roots.get("validatedrootindex").and_then(as_u32);
        }
        snapshot
    }
}

impl McpChainReader for SnapshotMcpReader {
    fn block_count(&self) -> u32 {
        self.block_count
    }

    fn node_version(&self) -> &str {
        self.version
            .as_deref()
            .unwrap_or(concat!("/Neo-RS:", env!("CARGO_PKG_VERSION"), "/"))
    }

    fn observed_node_version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    fn network_magic(&self) -> Option<u32> {
        self.network_magic
    }

    fn mempool_counts(&self) -> Option<(usize, usize)> {
        self.mempool_counts
    }

    fn peer_count(&self) -> Option<usize> {
        self.peer_count
    }

    fn state_heights(&self) -> Option<(Option<u32>, Option<u32>)> {
        if self.local_root_index.is_some() || self.validated_root_index.is_some() {
            Some((self.local_root_index, self.validated_root_index))
        } else {
            None
        }
    }
}

fn snapshot_request(req: &McpRequest) -> Option<SnapshotRequest> {
    if req.jsonrpc != "2.0" {
        return None;
    }
    match req.method.as_str() {
        "initialize" => Some(SnapshotRequest::Initialize),
        "tools/call" => match req.params.get("name")?.as_str()? {
            "neo_get_block_count" => Some(SnapshotRequest::BlockCount),
            "neo_get_node_status" => Some(SnapshotRequest::NodeStatus),
            _ => None,
        },
        _ => None,
    }
}

/// Reads at most `max_bytes + 1` bytes up to `\n`, returning `Ok(None)` on clean EOF
/// and `Ok(Some((line, true)))` when a line exceeds `max_bytes` (draining its tail).
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<(Vec<u8>, bool)>> {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if buf.is_empty() && !oversized {
                Ok(None)
            } else {
                Ok(Some((buf, oversized)))
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..=pos];
            if !oversized {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    oversized = true;
                } else {
                    buf.extend_from_slice(chunk);
                }
            }
            reader.consume(pos + 1);
            return Ok(Some((buf, oversized)));
        }
        let consumed = available.len();
        if !oversized {
            if buf.len().saturating_add(consumed) > max_bytes {
                oversized = true;
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(consumed);
    }
}

fn write_json_line<W: Write>(writer: &mut W, value: &impl serde::Serialize) -> Result<()> {
    serde_json::to_writer(&mut *writer, value).context("failed to encode MCP JSON response")?;
    writer
        .write_all(b"\n")
        .context("failed to write MCP newline terminator")?;
    writer.flush().context("failed to flush MCP stdout")?;
    Ok(())
}

/// Drives the newline-delimited MCP `stdio` loop over arbitrary reader/writer handles.
pub(crate) fn serve_mcp_lines<R, W, F>(
    reader: &mut R,
    writer: &mut W,
    mut load_chain_reader: F,
) -> Result<()>
where
    R: BufRead,
    W: Write,
    F: FnMut(SnapshotRequest) -> SnapshotMcpReader,
{
    while let Some((raw, oversized)) =
        read_bounded_line(reader, MAX_MCP_STDIO_LINE_BYTES).context("failed reading MCP stdin")?
    {
        if oversized {
            let err = McpResponse {
                jsonrpc: "2.0",
                id: Value::Null,
                result: None,
                error: Some(json!({
                    "code": -32600,
                    "message": format!("MCP request exceeds {MAX_MCP_STDIO_LINE_BYTES} byte limit")
                })),
            };
            write_json_line(writer, &err)?;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&raw) else {
            let err = McpResponse {
                jsonrpc: "2.0",
                id: Value::Null,
                result: None,
                error: Some(json!({ "code": -32700, "message": "input line must be valid UTF-8" })),
            };
            write_json_line(writer, &err)?;
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: McpRequest = match serde_json::from_str(trimmed) {
            Ok(parsed) => parsed,
            Err(e) => {
                let err = McpResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(json!({
                        "code": -32700,
                        "message": format!("invalid JSON-RPC request: {e}")
                    })),
                };
                write_json_line(writer, &err)?;
                continue;
            }
        };
        // Keep stdio's historical suppression of missing or explicit null ids.
        if req.id.as_ref().is_none_or(Value::is_null) {
            continue;
        }
        let chain_reader =
            snapshot_request(&req).map_or_else(SnapshotMcpReader::default, &mut load_chain_reader);
        let mut resp = handle_mcp_request(&req, &chain_reader);
        // The live HTTP reader also supports portfolio, contracts, application
        // logs and simulation. The snapshot reader cannot perform those calls.
        if req.method == "tools/list"
            && let Some(tools) = resp.result.as_mut().and_then(|r| r["tools"].as_array_mut())
        {
            tools.retain(|tool| {
                matches!(
                    tool["name"].as_str(),
                    Some(
                        "neo_get_block_count"
                            | "neo_get_node_status"
                            | "neo_format_nep17_amount"
                            | "neo_wrap_untrusted_text"
                            | "neo_decode_address_or_hash"
                    )
                )
            });
        }
        write_json_line(writer, &resp)?;
    }
    Ok(())
}

/// Runs the read-only MCP `stdio` server backed by a live `neo-node` JSON-RPC URL.
pub(crate) async fn run_mcp_stdio(rpc_url: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(RPC_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .context("failed to build HTTP client for neo-node mcp")?;
    let rpc_url = rpc_url.to_string();
    let handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut reader = stdin.lock();
        let mut writer = stdout.lock();
        serve_mcp_lines(&mut reader, &mut writer, |request| {
            handle.block_on(SnapshotMcpReader::fetch(&client, &rpc_url, request))
        })
    })
    .await
    .context("MCP stdio task panicked")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn status_network_requires_protocol_magic_and_preserves_independent_observations() {
        let mut reader = SnapshotMcpReader::default();
        for value in [
            json!(null),
            json!(-1),
            json!("42"),
            json!(1.5),
            json!(u64::MAX),
        ] {
            reader.observe_version(Some(json!({"protocol":{"network":value},"useragent":"v"})));
            assert_eq!(reader.network_magic(), None);
            assert_eq!(reader.observed_node_version(), Some("v"));
        }
        reader.observe_version(Some(json!({"network":123,"useragent":"v"})));
        assert_eq!(reader.network_magic(), None);
        reader.observe_version(Some(json!({"protocol":{"network":u32::MAX}})));
        assert_eq!(reader.network_magic(), Some(u32::MAX));
        assert_eq!(reader.observed_node_version(), None);
        reader.observe_version(None);
        assert_eq!(reader.network_magic(), None);
    }

    #[test]
    fn mcp_stdio_pool_counts_require_both_arrays_and_a_matching_reply() {
        let counts = |raw: &str| {
            decode_snapshot::<RpcObject<PoolCounts>>(raw.as_bytes())
                .map(|RpcObject(v)| (v.verified, v.unverified))
        };
        assert_eq!(
            counts(r#"{"result":{"verified":[],"unverified":[]}}"#),
            Some((0, 0))
        );
        assert_eq!(
            counts(r#"{"id":1,"result":{"height":0,"unverified":["b"],"verified":["a","c"]}}"#),
            Some((2, 1))
        );
        for raw in [
            r#"{"jsonrpc":"1.0","id":1,"result":{"verified":[],"unverified":[]}}"#,
            r#"{"jsonrpc":null,"id":1,"result":{"verified":[],"unverified":[]}}"#,
            r#"{"id":1,"result":{"verified":[null,false,{}],"unverified":[]}}"#,
            r#"{"id":1,"result":{"verified":[""],"unverified":[]}}"#,
            r#"{"id":1,"result":{"verified":[],"unverified":["  "]}}"#,
            r#"{"id":1,"result":{"verified":[],"unverified":[1]}}"#,
            r#"{"id":null,"result":{"verified":[],"unverified":[]}}"#,
            r#"{"id":"1","result":{"verified":[],"unverified":[]}}"#,
            r#"{"id":2,"result":{"verified":[],"unverified":[]}}"#,
            r#"{"error":null,"result":{"verified":[],"unverified":[]}}"#,
            r#"{"id":1,"result":{"verified":null,"unverified":[]}}"#,
            r#"{"id":1,"result":{"verified":[]}}"#,
            r#"{"id":1,"result":{"unverified":[]}}"#,
            r#"{"id":1,"result":["a"]}"#,
            r#"{"id":1,"result":[[],[]]}"#,
            r#"[1,{"verified":[],"unverified":[]}]"#,
        ] {
            assert_eq!(counts(raw), None, "{raw}");
        }
    }

    #[test]
    #[ignore = "local JSON decoding comparison for two large memory pool lists"]
    fn mcp_stdio_pool_counts_timing() {
        let hash = format!("0x{}", "12".repeat(32));
        let raw = serde_json::to_vec(&json!({
            "id":1, "result":{"verified":vec![&hash; 25_000],"unverified":vec![&hash; 25_000]},
        }))
        .unwrap();
        let mut micros = [Vec::new(), Vec::new()];
        for _ in 0..7 {
            for idx in [0, 1, 1, 0] {
                let bytes = std::hint::black_box(&raw);
                let start = std::time::Instant::now();
                let counts = if idx == 0 {
                    let value: Value = serde_json::from_slice(bytes).unwrap();
                    let pool = &value["result"];
                    (
                        pool["verified"].as_array().unwrap().len(),
                        pool["unverified"].as_array().unwrap().len(),
                    )
                } else {
                    let RpcObject(parsed) =
                        decode_snapshot::<RpcObject<PoolCounts>>(bytes).unwrap();
                    (parsed.verified, parsed.unverified)
                };
                micros[idx].push(start.elapsed().as_micros());
                assert_eq!(counts, (25_000, 25_000));
            }
        }
        for timings in &mut micros {
            timings.sort_unstable();
        }
        eprintln!(
            "pool_bytes={} values_us={} counts_us={}",
            raw.len(),
            micros[0][7],
            micros[1][7]
        );
    }

    #[test]
    fn mcp_stdio_ping_and_notifications_do_not_fetch_chain_state() {
        let inputs = [
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":"health","method":"ping"}),
            json!({"jsonrpc":"2.0","id":0,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":9_007_199_254_740_993u64,"method":"ping"}),
            json!({"jsonrpc":"1.0","id":"invalid","method":"ping"}),
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":0}}),
        ];
        let input = inputs
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = Vec::new();
        serve_mcp_lines(&mut Cursor::new(input.as_bytes()), &mut out, |_| {
            panic!("unexpected chain read")
        })
        .unwrap();
        let responses = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(responses.len(), 4);
        for (reply, request) in responses.iter().zip(&inputs[1..4]) {
            assert_eq!(
                *reply,
                json!({"jsonrpc":"2.0","id":request["id"],"result":{}})
            );
        }
        assert_eq!(responses[3]["error"]["code"], -32600);
    }

    #[test]
    fn mcp_stdio_serves_catalog_live_status_notifications_and_errors() {
        let input = concat!(
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"neo_get_node_status","arguments":{}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"neo_format_nep17_amount","arguments":{"raw_amount":"123456789","decimals":8}}}"#,
            "\n",
            "{not-valid-json\n",
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"neo_get_block_count","arguments":{}}}"#,
            "\n",
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        let fetch_calls = AtomicUsize::new(0);

        serve_mcp_lines(&mut reader, &mut out, |_| {
            fetch_calls.fetch_add(1, Ordering::Relaxed);
            SnapshotMcpReader {
                version: Some("/Neo-RS:test/".to_string()),
                network_magic: Some(894_710_606),
                block_count: 1234,
                peer_count: Some(9),
                mempool_counts: Some((3, 0)),
                local_root_index: Some(1233),
                validated_root_index: Some(1230),
            }
        })
        .expect("serve ok");

        // Notification produced no response; only 3 live fetches (`initialize`, `node_status`, `block_count`).
        assert_eq!(fetch_calls.load(Ordering::Relaxed), 3);
        let lines: Vec<Value> = String::from_utf8(out)
            .expect("utf8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json line"))
            .collect();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["readOnly"], true);
        assert_eq!(lines[1]["id"], 2);
        let tools = lines[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(
            tools
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "neo_get_block_count",
                "neo_get_node_status",
                "neo_format_nep17_amount",
                "neo_wrap_untrusted_text",
                "neo_decode_address_or_hash",
            ]
        );
        assert_eq!(lines[2]["id"], 3);
        let status_text = lines[2]["result"]["content"][0]["text"]
            .as_str()
            .expect("text");
        let status: Value = serde_json::from_str(status_text).expect("status json");
        assert_eq!(status["block_count"], 1234);
        assert_eq!(status["network_magic"], 894_710_606);
        assert_eq!(status["state_lag"], 3);
        assert_eq!(lines[3]["id"], 4);
        assert!(
            lines[3]["result"]["content"][0]["text"]
                .as_str()
                .expect("text")
                .contains("1.23456789")
        );
        assert_eq!(lines[4]["error"]["code"], -32700);
        assert_eq!(lines[5]["id"], 5);
        assert!(
            lines[5]["result"]["content"][0]["text"]
                .as_str()
                .expect("text")
                .contains("1234")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_stdio_reads_only_requested_data_and_reports_both_pool_counts() {
        use axum::{Json, Router, routing::post};
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = calls.clone();
        let mode = Arc::new(Mutex::new("ok"));
        let mode_for_mock = mode.clone();
        let app = Router::new().route("/", post(move |Json(request): Json<Value>| {
            let calls = observed.clone();
            let mode = *mode_for_mock.lock().unwrap();
            async move {
                let method = request["method"].as_str().unwrap();
                calls.lock().unwrap().push((method.to_string(),request["params"].clone()));
                if mode == "partial" && method == "getversion" {
                    return Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"busy"}}));
                }
                if mode == "wrong_id" && method == "getblockcount" {
                    return Json(json!({"jsonrpc":"2.0","id":88,"result":100_000}));
                }
                if mode == "oversized" && method == "getrawmempool" {
                    return Json(json!({"jsonrpc":"2.0","id":88,"result":{"verified":["wrong"],"unverified":[]}}));
                }
                if mode == "wrong_version" && method == "getconnectioncount" {
                    return Json(json!({"jsonrpc":"1.0","id":1,"result":42}));
                }
                let result = match method {
                    "getblockcount" if mode == "overflow" => json!(u64::MAX),
                    "getrawmempool" if mode == "partial" => json!(["a"]),
                    "getrawmempool" if mode == "wrong_version" => json!({"verified":[null,false,{}],"unverified":[]}),
                    "getstateheight" if mode == "partial" => json!({"localrootindex":-1}),
                    "getconnectioncount" if mode == "partial" => {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        json!(0)
                    }
                    "getversion" if mode == "oversized" =>
                        json!({"useragent":"too-large", "padding":"x".repeat(MAX_MCP_STDIO_LINE_BYTES)}),
                    "getversion" if mode == "testnet" =>
                        json!({"useragent":"test-node","protocol":{"network":894_710_606}}),
                    "getversion" if mode == "wrong_version" =>
                        json!({"useragent":"test-node","protocol":{"network":u64::MAX}}),
                    "getversion" => json!({"useragent":"test-node","protocol":{"network":860_833_102}}),
                    "getblockcount" => json!(2),
                    "getconnectioncount" => json!(3),
                    "getrawmempool" if request["params"] == json!([true]) =>
                        json!({"height":1,"verified":["a"],"unverified":["b","c"]}),
                    "getrawmempool" => json!(["a"]),
                    "getstateheight" => json!({"localrootindex":1,"validatedrootindex":0}),
                    "getdeferredtransactioncount" => json!(0),
                    _ => panic!("unexpected call {method}"),
                };
                Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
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
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap();
        let handle = tokio::runtime::Handle::current();
        let responses = tokio::task::spawn_blocking(move || {
            let mut results = Vec::new();
            for (scenario, method, params) in [
                ("ok", "initialize", json!({})),
                ("ok", "tools/call", json!({"name":"neo_get_block_count"})),
                ("ok", "tools/call", json!({"name":"neo_get_node_status"})),
                ("ok", "tools/list", json!({})),
                (
                    "partial",
                    "tools/call",
                    json!({"name":"neo_get_node_status"}),
                ),
                (
                    "overflow",
                    "tools/call",
                    json!({"name":"neo_get_node_status"}),
                ),
                (
                    "wrong_id",
                    "tools/call",
                    json!({"name":"neo_get_block_count"}),
                ),
                ("ok", "tools/call", json!({"name":"neo_get_block_count"})),
                (
                    "oversized",
                    "tools/call",
                    json!({"name":"neo_get_node_status"}),
                ),
                (
                    "wrong_version",
                    "tools/call",
                    json!({"name":"neo_get_node_status"}),
                ),
                ("ok", "tools/call", json!({"name":"neo_get_node_status"})),
                (
                    "testnet",
                    "tools/call",
                    json!({"name":"neo_get_node_status"}),
                ),
            ] {
                *mode.lock().unwrap() = scenario;
                let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
                let mut out = Vec::new();
                serve_mcp_lines(&mut Cursor::new(request.to_string()), &mut out, |request| {
                    handle.block_on(SnapshotMcpReader::fetch(&client, &url, request))
                })
                .unwrap();
                let mut received = std::mem::take(&mut *calls.lock().unwrap());
                received.sort_by(|a, b| a.0.cmp(&b.0));
                results.push((received, serde_json::from_slice::<Value>(&out).unwrap()));
            }
            results
        })
        .await
        .unwrap();
        mock.abort();
        let status: Value = serde_json::from_str(
            responses[2].1["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(responses[0].0, vec![("getversion".to_string(), json!([]))]);
        assert_eq!(
            responses[1].0,
            vec![("getblockcount".to_string(), json!([]))]
        );
        assert_eq!(
            responses[2].0,
            vec![
                ("getblockcount".to_string(), json!([])),
                ("getconnectioncount".to_string(), json!([])),
                ("getrawmempool".to_string(), json!([true])),
                ("getstateheight".to_string(), json!([])),
                ("getversion".to_string(), json!([])),
            ]
        );
        assert!(responses[3].0.is_empty());
        assert_eq!(status["block_count"], 2);
        assert_eq!(status["node_version"], "test-node");
        assert_eq!(status["network_magic"], 860_833_102);
        assert_eq!(status["mempool_verified"], 1);
        assert_eq!(status["mempool_unverified"], 2);
        assert_eq!(status["state_lag"], 1);
        let partial: Value = serde_json::from_str(
            responses[4].1["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(partial["block_count"], 2);
        for field in [
            "node_version",
            "network_magic",
            "peer_count",
            "mempool_verified",
            "mempool_unverified",
            "state_lag",
        ] {
            assert_eq!(partial.get(field), Some(&Value::Null), "{field}");
        }
        assert_eq!(responses[5].0, responses[1].0);
        assert_eq!(responses[5].1["error"]["code"], -32000);
        assert_eq!(
            responses[6].1["error"]["code"], -32000,
            "{}",
            responses[6].1
        );
        assert_eq!(responses[7], responses[1]);
        let oversized: Value = serde_json::from_str(
            responses[8].1["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(oversized["block_count"], 2);
        assert_eq!(oversized["peer_count"], 3);
        assert!(oversized["node_version"].is_null(), "{oversized}");
        assert!(oversized["mempool_verified"].is_null());
        assert!(oversized["mempool_unverified"].is_null());
        let malformed: Value = serde_json::from_str(
            responses[9].1["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(malformed["block_count"], 2);
        assert_eq!(malformed["node_version"], "test-node");
        assert_eq!(malformed.get("network_magic"), Some(&Value::Null));
        for key in ["peer_count", "mempool_verified", "mempool_unverified"] {
            assert_eq!(malformed.get(key), Some(&Value::Null));
        }
        assert_eq!(responses[10], responses[2]);
        assert_eq!(responses[11].0, responses[2].0);
        let testnet: Value = serde_json::from_str(
            responses[11].1["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(testnet["network_magic"], 894_710_606);
        assert_eq!(testnet["block_count"], 2);
    }

    #[test]
    fn mcp_stdio_rejects_oversized_line_and_recovers_for_next_request() {
        let mut raw = vec![b'a'; MAX_MCP_STDIO_LINE_BYTES + 16];
        raw.push(b'\n');
        raw.extend_from_slice(br#"{"jsonrpc":"2.0","id":9,"method":"tools/list"}"#);
        raw.push(b'\n');
        let mut reader = Cursor::new(raw);
        let mut out = Vec::new();
        serve_mcp_lines(&mut reader, &mut out, |_| SnapshotMcpReader::default())
            .expect("serve recovers");
        let lines: Vec<Value> = String::from_utf8(out)
            .expect("utf8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["error"]["code"], -32600);
        assert_eq!(lines[1]["id"], 9);
    }
}
