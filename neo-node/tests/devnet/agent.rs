//! MCP client with one temporary credential on a disposable chain.
use super::Network;
use anyhow::{Context, Result, ensure};
use neo_cryptography::Hex;
use serde_json::{Value, json};
use std::{io::Write, process::Command, time::Duration};
use tempfile::{NamedTempFile, TempPath};
use zeroize::Zeroizing;

#[path = "agent/network.rs"]
mod network;
pub(super) use network::NetworkClient;

pub(super) struct Agent {
    client: reqwest::Client,
    port: u16,
    token: Zeroizing<String>,
    file: TempPath,
}

impl Agent {
    pub(super) fn new(net: &Network) -> Result<Self> {
        let token = Zeroizing::new(Hex::encode(neo_primitives::random::random_array::<32>()));
        let mut file = NamedTempFile::new_in(net.root.path())?;
        file.write_all(token.as_bytes())?;
        Ok(Self {
            client: net.client.clone(),
            // choose_base checks this slot. These tests leave the RPC
            // port of member 3 unused.
            port: net.base + 43,
            token,
            file: file.into_temp_path(),
        })
    }

    pub(super) fn configure(&self, cmd: &mut Command) {
        cmd.arg("--agent")
            .arg("--agent-token-file")
            .arg(self.file.as_os_str())
            .arg("--agent-port")
            .arg(self.port.to_string());
    }

    pub(super) fn configure_script(&self, cmd: &mut Command) {
        cmd.arg("--token-file")
            .arg(self.file.as_os_str())
            .arg("--port")
            .arg(self.port.to_string());
    }

    pub(super) fn configure_control(&self, cmd: &mut Command) {
        cmd.arg("--agent-control-token-file")
            .arg(self.file.as_os_str());
    }

    async fn envelope(&self, method: &str, params: Value) -> Result<Value> {
        // Admission may take up to eight seconds. Never replay a write.
        let timeout = match params["name"].as_str() {
            Some("neo_release_transaction" | "neo_recheck_transaction") => 12,
            Some("neo_devnet_validator") => 15,
            _ => 5,
        };
        let reply: Value = self
            .client
            .post(format!("http://127.0.0.1:{}/mcp", self.port))
            .timeout(Duration::from_secs(timeout))
            .bearer_auth(self.token.as_str())
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            reply["jsonrpc"] == "2.0" && reply["id"] == 1,
            "unexpected MCP reply"
        );
        Ok(reply)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let mut reply = self.envelope(method, params).await?;
        ensure!(
            reply.get("error").is_none() && reply["result"].is_object(),
            "MCP {method} failed with code {:?}",
            reply["error"]["code"].as_i64()
        );
        Ok(reply["result"].take())
    }

    pub(super) async fn list(&self) -> Result<Value> {
        self.request("tools/list", json!({})).await
    }

    pub(super) async fn call(&self, tool: &str, args: Value) -> Result<Value> {
        self.invoke(tool, args, false).await
    }

    /// A valid request outside this credential's catalog is a protocol error.
    pub(super) async fn unavailable(&self, tool: &str, args: Value) -> Result<()> {
        let reply = self
            .envelope("tools/call", json!({"name":tool, "arguments":args}))
            .await?;
        ensure!(
            reply.get("result").is_none()
                && reply["error"]["code"] == -32602
                && reply["error"]["message"] == "unknown or unavailable tool",
            "expected unavailable tool {tool}"
        );
        Ok(())
    }

    /// A known tool can separately reject a stale or inapplicable action.
    pub(super) async fn rejected(&self, tool: &str, args: Value, reason: &str) -> Result<()> {
        let error = self.invoke(tool, args, true).await?;
        ensure!(
            error["message"]
                .as_str()
                .is_some_and(|s| s.contains(reason)),
            "expected {tool} rejection for {reason}"
        );
        Ok(())
    }

    async fn invoke(&self, tool: &str, args: Value, expected_error: bool) -> Result<Value> {
        let result = self
            .request("tools/call", json!({"name":tool, "arguments":args}))
            .await
            .with_context(|| format!("call {tool}"))?;
        let first = &result["content"][0];
        ensure!(
            result["isError"] == expected_error && first["type"] == "text",
            "unexpected {tool} result, expected isError={expected_error}"
        );
        let text = first["text"].as_str().context("missing MCP text")?;
        serde_json::from_str(text).with_context(|| format!("decode {tool} result"))
    }
}
