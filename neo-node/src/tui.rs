//! Lightweight terminal status dashboard (`neo-node tui`) over JSON-RPC.
//!
//! Renders live height, peer count, mempool depth, state-root watermark, and
//! client user-agent using pure ANSI escape sequences with zero extra TUI
//! crate dependencies. Supports `--once` for scriptable SSH/tmux snapshots.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::time::Duration;

/// Snapshot fetched from a running Neo N3 JSON-RPC endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NodeStatusSnapshot {
    pub(crate) user_agent: Option<String>,
    pub(crate) network: Option<u32>,
    pub(crate) block_count: Option<u64>,
    pub(crate) peer_count: Option<u64>,
    pub(crate) mempool_size: Option<usize>,
    pub(crate) deferred_relay_count: Option<u64>,
    pub(crate) local_root_index: Option<u64>,
    pub(crate) validated_root_index: Option<u64>,
    pub(crate) errors: Vec<String>,
}

/// Formats one human-readable dashboard frame without requiring an interactive TTY.
#[must_use]
pub(crate) fn render_dashboard_frame(rpc_url: &str, snap: &NodeStatusSnapshot) -> String {
    let fmt_u64 = |v: Option<u64>| v.map_or_else(|| "n/a".to_string(), |n| n.to_string());
    let tip_u64 = snap.block_count.and_then(|c| c.checked_sub(1));
    let tip = tip_u64.map_or_else(|| "n/a".to_string(), |n| n.to_string());
    let local_lag = match (tip_u64, snap.local_root_index) {
        (Some(t), Some(local)) => format!(" (lag={})", t.saturating_sub(local)),
        _ => String::new(),
    };
    let val_lag = match (snap.local_root_index, snap.validated_root_index) {
        (Some(local), Some(valid)) => format!(" (lag={})", local.saturating_sub(valid)),
        _ => String::new(),
    };
    let network = snap
        .network
        .map_or_else(|| "n/a".to_string(), |n| format!("0x{n:08x}"));
    let mut out = String::new();
    out.push_str("=== Neo-RS Node Dashboard ===\n");
    out.push_str(&format!("RPC Endpoint    : {rpc_url}\n"));
    out.push_str(&format!(
        "User Agent      : {}\n",
        snap.user_agent.as_deref().unwrap_or("n/a")
    ));
    out.push_str(&format!("Network Magic   : {network}\n"));
    out.push_str(&format!(
        "Chain Tip       : {tip} (count={})\n",
        fmt_u64(snap.block_count)
    ));
    out.push_str(&format!("Connected Peers : {}\n", fmt_u64(snap.peer_count)));
    out.push_str(&format!(
        "Mempool Size    : {}\n",
        snap.mempool_size
            .map_or_else(|| "n/a".to_string(), |n| n.to_string())
    ));
    if let Some(deferred) = snap.deferred_relay_count {
        out.push_str(&format!("Deferred Relay  : {deferred}\n"));
    }
    out.push_str(&format!(
        "StateRoot Local : {}{local_lag}\n",
        fmt_u64(snap.local_root_index)
    ));
    out.push_str(&format!(
        "StateRoot Valid : {}{val_lag}\n",
        fmt_u64(snap.validated_root_index)
    ));
    if !snap.errors.is_empty() {
        out.push_str(&format!("Warnings        : {}\n", snap.errors.join("; ")));
    }
    out
}

/// Maximum JSON-RPC response body accepted by `neo-node tui` (16 MiB).
const MAX_TUI_RPC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

async fn rpc_call(client: &reqwest::Client, url: &str, method: &str) -> Result<Value> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": [],
    });
    let mut resp = client
        .post(url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("{method} request failed"))?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("{method}: HTTP {status}");
    }
    let mut raw = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("{method} response read failed"))?
    {
        if raw.len().saturating_add(chunk.len()) > MAX_TUI_RPC_RESPONSE_BYTES {
            anyhow::bail!("{method}: response exceeds {MAX_TUI_RPC_RESPONSE_BYTES} bytes");
        }
        raw.extend_from_slice(&chunk);
    }
    let payload: Value =
        serde_json::from_slice(&raw).with_context(|| format!("{method} JSON decode failed"))?;
    if let Some(err) = payload.get("error") {
        anyhow::bail!("{method}: {err}");
    }
    payload
        .get("result")
        .cloned()
        .context(format!("{method}: missing result"))
}

/// Collects a single [`NodeStatusSnapshot`] from `rpc_url`.
pub(crate) async fn fetch_snapshot(client: &reqwest::Client, rpc_url: &str) -> NodeStatusSnapshot {
    let mut snap = NodeStatusSnapshot::default();
    match rpc_call(client, rpc_url, "getversion").await {
        Ok(v) => {
            snap.user_agent = v
                .get("useragent")
                .and_then(Value::as_str)
                .map(str::to_string);
            snap.network = v
                .get("protocol")
                .and_then(|p| p.get("network"))
                .or_else(|| v.get("network"))
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
        }
        Err(e) => snap.errors.push(e.to_string()),
    }
    match rpc_call(client, rpc_url, "getblockcount").await {
        Ok(v) => snap.block_count = v.as_u64(),
        Err(e) => snap.errors.push(e.to_string()),
    }
    match rpc_call(client, rpc_url, "getconnectioncount").await {
        Ok(v) => snap.peer_count = v.as_u64(),
        Err(e) => snap.errors.push(e.to_string()),
    }
    match rpc_call(client, rpc_url, "getrawmempool").await {
        Ok(v) => snap.mempool_size = v.as_array().map(Vec::len),
        Err(e) => snap.errors.push(e.to_string()),
    }
    match rpc_call(client, rpc_url, "getstateheight").await {
        Ok(v) => {
            snap.local_root_index = v.get("localrootindex").and_then(Value::as_u64);
            snap.validated_root_index = v.get("validatedrootindex").and_then(Value::as_u64);
        }
        Err(_) => {
            // StateService may be disabled on non-state nodes; omit from warnings.
        }
    }
    if let Ok(v) = rpc_call(client, rpc_url, "getdeferredtransactioncount").await {
        snap.deferred_relay_count = v.as_u64();
    }
    snap
}

/// Runs the terminal status dashboard until Ctrl-C (or exits after one frame when `once`).
pub(crate) async fn run_tui(rpc_url: &str, interval_ms: u64, once: bool) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("failed to build HTTP client for neo-node tui")?;
    let interval = Duration::from_millis(interval_ms.max(200));

    loop {
        let snap = fetch_snapshot(&client, rpc_url).await;
        let frame = render_dashboard_frame(rpc_url, &snap);
        if once {
            print!("{frame}");
            return Ok(());
        }
        print!("\x1b[2J\x1b[H{frame}");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_dashboard_frame_handles_populated_and_partial_snapshots() {
        let full = NodeStatusSnapshot {
            user_agent: Some("/neo-rs:0.26.0/".to_string()),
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
    async fn rpc_call_rejects_non_2xx_and_preserves_valid_result() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.expect("accept 1");
            let mut buf = [0u8; 2048];
            let _ = s1.read(&mut buf).await;
            let _ = s1
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;

            let (mut s2, _) = listener.accept().await.expect("accept 2");
            let _ = s2.read(&mut buf).await;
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
