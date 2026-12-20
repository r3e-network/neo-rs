//! Read-only Model Context Protocol (MCP) `stdio` transport (`neo-node mcp`).
//!
//! Speaks newline-delimited JSON-RPC 2.0 over `stdin`/`stdout`, reusing
//! [`neo_rpc_server::mcp::handle_mcp_request`] so HTTP (`POST /mcp`) and
//! `stdio` share one exact read-only tool catalog, taint-isolation sanitizer,
//! and zero-signing security posture.
#![forbid(unsafe_code)]

use crate::ops::tui::{NodeStatusSnapshot, fetch_snapshot};
use anyhow::{Context, Result};
use neo_rpc_server::mcp::{McpChainReader, McpRequest, McpResponse, handle_mcp_request};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::time::Duration;

/// Hard maximum byte length of a single incoming MCP `stdio` JSON-RPC line (1 MiB).
pub(crate) const MAX_MCP_STDIO_LINE_BYTES: usize = 1024 * 1024;

/// Read-only snapshot adapter implementing [`McpChainReader`] over one fetched RPC snapshot.
#[derive(Debug, Clone)]
pub(crate) struct SnapshotMcpReader {
    version: String,
    block_count: u32,
    peer_count: Option<usize>,
    mempool_size: Option<usize>,
    local_root_index: Option<u32>,
    validated_root_index: Option<u32>,
}

impl SnapshotMcpReader {
    #[must_use]
    pub(crate) fn from_snapshot(snap: &NodeStatusSnapshot) -> Self {
        let version = snap
            .user_agent
            .clone()
            .unwrap_or_else(|| format!("/Neo-RS:{}/", env!("CARGO_PKG_VERSION")));
        let block_count = snap
            .block_count
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let peer_count = snap.peer_count.and_then(|n| usize::try_from(n).ok());
        let local_root_index = snap.local_root_index.and_then(|n| u32::try_from(n).ok());
        let validated_root_index = snap
            .validated_root_index
            .and_then(|n| u32::try_from(n).ok());
        Self {
            version,
            block_count,
            peer_count,
            mempool_size: snap.mempool_size,
            local_root_index,
            validated_root_index,
        }
    }
}

impl McpChainReader for SnapshotMcpReader {
    fn block_count(&self) -> u32 {
        self.block_count
    }

    fn node_version(&self) -> &str {
        &self.version
    }

    fn mempool_counts(&self) -> Option<(usize, usize)> {
        self.mempool_size.map(|total| (total, 0))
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

fn request_needs_live_snapshot(req: &McpRequest) -> bool {
    match req.method.as_str() {
        "initialize" => true,
        "tools/call" => matches!(
            req.params.get("name").and_then(Value::as_str),
            Some("neo_get_block_count" | "neo_get_node_status")
        ),
        _ => false,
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
    F: FnMut() -> SnapshotMcpReader,
{
    let idle_reader = SnapshotMcpReader::from_snapshot(&NodeStatusSnapshot::default());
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
        // JSON-RPC 2.0 notifications omit `id` and expect no reply.
        if req.id.is_none() {
            continue;
        }
        let chain_reader = if request_needs_live_snapshot(&req) {
            load_chain_reader()
        } else {
            idle_reader.clone()
        };
        let resp = handle_mcp_request(&req, &chain_reader);
        write_json_line(writer, &resp)?;
    }
    Ok(())
}

/// Runs the read-only MCP `stdio` server backed by a live `neo-node` JSON-RPC URL.
pub(crate) async fn run_mcp_stdio(rpc_url: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("failed to build HTTP client for neo-node mcp")?;
    let rpc_url = rpc_url.to_string();
    let handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut reader = stdin.lock();
        let mut writer = stdout.lock();
        serve_mcp_lines(&mut reader, &mut writer, || {
            let snap = handle.block_on(fetch_snapshot(&client, &rpc_url));
            SnapshotMcpReader::from_snapshot(&snap)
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

        serve_mcp_lines(&mut reader, &mut out, || {
            fetch_calls.fetch_add(1, Ordering::Relaxed);
            SnapshotMcpReader::from_snapshot(&NodeStatusSnapshot {
                user_agent: Some("/Neo-RS:test/".to_string()),
                network: Some(860_833_102),
                block_count: Some(1234),
                peer_count: Some(9),
                mempool_size: Some(3),
                local_root_index: Some(1233),
                validated_root_index: Some(1230),
                ..NodeStatusSnapshot::default()
            })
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
        assert!(lines[1]["result"]["tools"].as_array().expect("tools").len() >= 5);
        assert_eq!(lines[2]["id"], 3);
        let status_text = lines[2]["result"]["content"][0]["text"]
            .as_str()
            .expect("text");
        let status: Value = serde_json::from_str(status_text).expect("status json");
        assert_eq!(status["block_count"], 1234);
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

    #[test]
    fn mcp_stdio_rejects_oversized_line_and_recovers_for_next_request() {
        let mut raw = vec![b'a'; MAX_MCP_STDIO_LINE_BYTES + 16];
        raw.push(b'\n');
        raw.extend_from_slice(br#"{"jsonrpc":"2.0","id":9,"method":"tools/list"}"#);
        raw.push(b'\n');
        let mut reader = Cursor::new(raw);
        let mut out = Vec::new();
        serve_mcp_lines(&mut reader, &mut out, || {
            SnapshotMcpReader::from_snapshot(&NodeStatusSnapshot::default())
        })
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
