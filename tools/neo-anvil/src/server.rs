use super::ForkSandbox;
use anyhow::{Context, Result, bail};
use neo_protocol::ProtocolSettings;
use std::sync::Arc;

/// Runs the local in-memory `neo-anvil` JSON-RPC sandbox until interrupted.
pub async fn run_dev_server(
    bind: &str,
    port: u16,
    network: &str,
    fork_rpc: Option<&str>,
    fork_block: Option<u32>,
) -> Result<()> {
    use axum::Router;
    use axum::extract::{DefaultBodyLimit, State};
    use axum::response::Json;
    use axum::routing::post;

    let settings = match network.to_ascii_lowercase().as_str() {
        "testnet" => ProtocolSettings::testnet(),
        "mainnet" => ProtocolSettings::mainnet(),
        other => bail!("unsupported dev network '{other}' (expected 'testnet' or 'mainnet')"),
    };
    let addr = crate::helpers::resolve_bind(bind, port).map_err(anyhow::Error::msg)?;
    if !addr.ip().is_loopback() {
        tracing::warn!(
            target: "neo::dev",
            %addr,
            "neo-node dev sandbox exposes unauthenticated privileged RPC on a non-loopback address"
        );
    }
    let mut inner_sandbox = ForkSandbox::new_in_memory(settings)?;
    if let Some(url) = fork_rpc {
        inner_sandbox
            .attach_remote_fork(url.to_string(), fork_block)
            .await?;
        let safe_url = crate::remote::redact_url(url);
        tracing::info!(
            target: "neo::dev",
            upstream = %safe_url,
            pinned_block = ?fork_block,
            "attached lazy remote RPC fork source"
        );
    }
    let sandbox = Arc::new(tokio::sync::Mutex::new(inner_sandbox));
    let shutdown_sandbox = Arc::clone(&sandbox);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind dev RPC listener on {addr}"))?;
    let bound = listener.local_addr()?;
    tracing::info!(
        target: "neo::dev",
        %bound,
        network,
        "neo-node dev sandbox started (methods: getblockcount, getversion, anvil_*)"
    );

    let route = Router::new()
        .route(
            "/",
            post(
                |State(sandbox): State<Arc<tokio::sync::Mutex<ForkSandbox>>>,
                 Json(body): Json<serde_json::Value>| async move {
                    let id = body.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    let method = body
                        .get("method")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let params = body
                        .get("params")
                        .and_then(serde_json::Value::as_array)
                        .map_or(&[][..], Vec::as_slice);
                    let mut guard = sandbox.lock().await;
                    let payload = match guard.dispatch_dev_rpc(method, params).await {
                        Ok(result) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result,
                        }),
                        Err((code, message)) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": code, "message": message },
                        }),
                    };
                    Json(payload)
                },
            ),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(sandbox);

    crate::helpers::serve_http1_default(listener, route, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await;

    let system = shutdown_sandbox.lock().await.system().clone();
    let _ = system.shutdown().await;
    tracing::info!(target: "neo::dev", "neo-node dev sandbox stopped");
    Ok(())
}
