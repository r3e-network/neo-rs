//! Heterogeneous C#/Rust Shadow Canary circuit-breaker for consensus validators.
//!
//! When configured via `NEO_SHADOW_CANARY_RPC`, cross-checks a local candidate
//! `StateRoot(index)` against an independent official Neo C# `v3.11.6` shadow
//! node's `getstateroot` RPC before signing. A single differing bit permanently
//! latches the breaker Fail-Closed until explicit operator intervention.

use neo_primitives::UInt256;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::error;

/// Environment variable activating the shadow canary RPC cross-check URL.
pub(crate) const SHADOW_CANARY_ENV: &str = "NEO_SHADOW_CANARY_RPC";

/// Maximum HTTP response body accepted from the shadow canary RPC endpoint (1 MiB).
const MAX_CANARY_RESPONSE_BYTES: usize = 1024 * 1024;

/// Fail-closed circuit-breaker guarding validator signing against consensus divergence.
#[derive(Debug)]
pub(crate) struct ShadowCanaryGuard {
    shadow_rpc_url: String,
    client: reqwest::Client,
    tripped: AtomicBool,
    trip_reason: Mutex<Option<String>>,
}

impl ShadowCanaryGuard {
    /// Creates a new canary guard querying `shadow_rpc_url`.
    pub(crate) fn new(shadow_rpc_url: String) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            shadow_rpc_url,
            client,
            tripped: AtomicBool::new(false),
            trip_reason: Mutex::new(None),
        })
    }

    /// Initializes the guard from `NEO_SHADOW_CANARY_RPC` when set and non-empty.
    pub(crate) fn from_env() -> anyhow::Result<Option<Self>> {
        let Ok(url) = std::env::var(SHADOW_CANARY_ENV) else {
            return Ok(None);
        };
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::new(trimmed.to_string())?))
    }

    /// Returns `true` if a mismatch has permanently latched this breaker open.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub(crate) fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::Acquire)
    }

    fn trip(&self, reason: String) -> anyhow::Error {
        self.tripped.store(true, Ordering::Release);
        let mut slot = self.trip_reason.lock();
        if slot.is_none() {
            *slot = Some(reason.clone());
        }
        error!(
            target: "neo::shadow_canary",
            reason = %reason,
            "SHADOW CANARY CIRCUIT-BREAKER TRIPPED — FAIL-CLOSED SIGNING HALT"
        );
        anyhow::anyhow!("shadow canary circuit-breaker tripped: {reason}")
    }

    fn ensure_not_tripped(&self) -> anyhow::Result<()> {
        if self.tripped.load(Ordering::Acquire) {
            let reason = self
                .trip_reason
                .lock()
                .clone()
                .unwrap_or_else(|| "prior divergence".to_string());
            anyhow::bail!("shadow canary circuit-breaker already tripped: {reason}");
        }
        Ok(())
    }

    async fn post_rpc(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let mut resp = self
            .client
            .post(&self.shadow_rpc_url)
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("shadow canary RPC request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("shadow canary {method} returned HTTP {status}");
        }
        if resp
            .content_length()
            .is_some_and(|len| len > MAX_CANARY_RESPONSE_BYTES as u64)
        {
            anyhow::bail!(
                "shadow canary {method} response exceeds {MAX_CANARY_RESPONSE_BYTES} bytes"
            );
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| anyhow::anyhow!("shadow canary RPC read failed: {e}"))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_CANARY_RESPONSE_BYTES {
                anyhow::bail!(
                    "shadow canary {method} response exceeds {MAX_CANARY_RESPONSE_BYTES} bytes"
                );
            }
            bytes.extend_from_slice(&chunk);
        }
        let payload: Value = serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("shadow canary RPC decode failed: {e}"))?;
        if let Some(err) = payload.get("error") {
            anyhow::bail!("shadow canary {method} returned error: {err}");
        }
        payload
            .get("result")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("shadow canary {method} missing result field"))
    }

    /// Verifies `local_root` at `index` matches the shadow node's `getstateroot`.
    ///
    /// Fails closed on any mismatch (latching permanently) or if the breaker
    /// was already tripped.
    pub(crate) async fn verify_state_root(
        &self,
        index: u32,
        local_root: &UInt256,
    ) -> anyhow::Result<()> {
        self.ensure_not_tripped()?;
        let result = self.post_rpc("getstateroot", json!([index])).await?;
        if let Some(remote_index) = result.get("index").and_then(Value::as_u64)
            && remote_index != u64::from(index)
        {
            return Err(self.trip(format!(
                "StateRoot height mismatch: requested={index} shadow={remote_index}"
            )));
        }
        let Some(root_hex) = result.get("roothash").and_then(Value::as_str) else {
            anyhow::bail!("shadow canary getstateroot({index}) missing result.roothash");
        };
        let remote_root = UInt256::from_str(root_hex.trim())
            .map_err(|_| anyhow::anyhow!("shadow canary returned invalid roothash '{root_hex}'"))?;
        if remote_root != *local_root {
            return Err(self.trip(format!(
                "StateRoot mismatch at height {index}: local={local_root} shadow={remote_root}"
            )));
        }
        Ok(())
    }

    /// Verifies finalized parent block hash `local_hash` at `index` matches the
    /// shadow node's `getblockhash` before broadcasting dBFT proposals or commits.
    pub(crate) async fn verify_block_hash(
        &self,
        index: u32,
        local_hash: &UInt256,
    ) -> anyhow::Result<()> {
        self.ensure_not_tripped()?;
        let result = self.post_rpc("getblockhash", json!([index])).await?;
        let Some(hash_hex) = result.as_str() else {
            anyhow::bail!("shadow canary getblockhash({index}) result is not a string");
        };
        let remote_hash = UInt256::from_str(hash_hex.trim()).map_err(|_| {
            anyhow::anyhow!("shadow canary returned invalid block hash '{hash_hex}'")
        })?;
        if remote_hash != *local_hash {
            return Err(self.trip(format!(
                "block hash mismatch at height {index}: local={local_hash} shadow={remote_hash}"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn shadow_canary_accepts_match_and_latches_on_single_bit_mismatch() {
        let good_root = UInt256::from([0xAA; 32]);
        let mut bad_bytes = [0xAA; 32];
        bad_bytes[31] ^= 0x01;
        let bad_root = UInt256::from(bad_bytes);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let root_str = good_root.to_string();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.expect("read");
                let body =
                    format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"roothash":"{root_str}"}}}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let guard = Arc::new(ShadowCanaryGuard::new(format!("http://{addr}/")).expect("guard"));
        guard
            .verify_state_root(10, &good_root)
            .await
            .expect("matching root passes");
        assert!(!guard.is_tripped());

        let err = guard
            .verify_state_root(10, &bad_root)
            .await
            .expect_err("1-bit mismatch must trip breaker");
        assert!(err.to_string().contains("tripped"));
        assert!(guard.is_tripped());

        // Subsequent matching call MUST stay latched fail-closed.
        let latched = guard
            .verify_state_root(10, &good_root)
            .await
            .expect_err("breaker stays latched");
        assert!(latched.to_string().contains("already tripped"));
        server.await.expect("join");
    }

    #[tokio::test]
    async fn shadow_canary_verifies_parent_block_hash_and_trips_on_mismatch() {
        let good_hash = UInt256::from([0x5A; 32]);
        let mut bad_bytes = [0x5A; 32];
        bad_bytes[0] ^= 0x80;
        let bad_hash = UInt256::from(bad_bytes);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hash_str = good_hash.to_string();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.expect("read");
                let body = format!(r#"{{"jsonrpc":"2.0","id":1,"result":"{hash_str}"}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let guard = ShadowCanaryGuard::new(format!("http://{addr}/")).expect("guard");
        guard
            .verify_block_hash(99, &good_hash)
            .await
            .expect("matching parent block hash passes");
        let err = guard
            .verify_block_hash(99, &bad_hash)
            .await
            .expect_err("1-bit parent block hash mismatch must trip breaker");
        assert!(err.to_string().contains("tripped"));
        assert!(guard.is_tripped());
        server.await.expect("join");
    }

    #[tokio::test]
    async fn shadow_canary_rejects_non_2xx_and_oversized_responses() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept 502");
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.expect("read");
            let resp =
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad";
            sock.write_all(resp.as_bytes()).await.expect("write");

            let (mut sock, _) = listener.accept().await.expect("accept oversize");
            let _ = sock.read(&mut buf).await.expect("read");
            let body = "a".repeat(MAX_CANARY_RESPONSE_BYTES + 1);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(hdr.as_bytes()).await.expect("write hdr");
            let _ = sock.write_all(body.as_bytes()).await;
            let _ = sock.shutdown().await;
        });

        let guard = ShadowCanaryGuard::new(format!("http://{addr}/")).expect("guard");
        let root = UInt256::from([0x11; 32]);
        let err_status = guard
            .verify_state_root(1, &root)
            .await
            .expect_err("502 must fail");
        assert!(err_status.to_string().contains("HTTP 502"));
        assert!(!guard.is_tripped());

        let err_size = guard
            .verify_state_root(1, &root)
            .await
            .expect_err("oversized body must fail");
        assert!(err_size.to_string().contains("exceeds"));
        assert!(!guard.is_tripped());
        server.await.expect("join");
    }
}
