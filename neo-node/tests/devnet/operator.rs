//! Exercise the ordinary full-node console, mempool and read-only explorer
//! against the same isolated genesis. No validator is active during review.
use super::{Network, isolated_command, transfer};
use anyhow::{Context, Result, ensure};
use neo_execution::{GasToken, NativeContract};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::{
    fs,
    process::{Command, Stdio},
};
use zeroize::Zeroizing;

#[cfg(all(feature = "admin", feature = "mcp"))]
#[path = "operator/agent_checks.rs"]
mod agent_checks;
#[path = "operator/council.rs"]
mod council;

const NOTE: &str = "local review marker";

async fn gas_balance(net: &Network, account: &Value) -> Result<String> {
    let balance = net.rpc(1, "invokefunction", json!([
        GasToken::new().hash().to_string(), "balanceOf", [{"type":"Hash160","value":account}]
    ])).await?;
    assert_eq!(balance["state"], "HALT", "{balance}");
    Ok(balance["stack"][0]["value"]
        .as_str()
        .context("GAS balance")?
        .to_owned())
}

pub(super) async fn start(net: &mut Network, diagnostics: &str) -> Result<()> {
    prepare(net, diagnostics)?;
    launch_with(net, |_| {}).await
}

fn prepare(net: &Network, diagnostics: &str) -> Result<()> {
    let dir = net.root.path().join("chain/node-1");
    let mut config =
        fs::read_to_string(dir.join("node.toml"))?.parse::<toml_edit::DocumentMut>()?;
    config["role"] = toml_edit::value("full");
    for key in ["role_public_key", "dbft", "unlock_wallet"] {
        config.remove(key);
    }
    fs::write(dir.join("review.toml"), format!("{config}\n{diagnostics}"))?;
    Ok(())
}

pub(super) async fn launch_with(
    net: &mut Network,
    configure: impl FnOnce(&mut Command),
) -> Result<()> {
    let dir = net.root.path().join("chain/node-1");
    let mut cmd = isolated_command();
    cmd.current_dir(&dir)
        .args([
            "--config",
            "review.toml",
            "--stop-on-eof",
            "--no-fast-sync",
            "--web",
            "--admin-port",
            &(net.base + 30).to_string(),
            "--explorer",
            "--explorer-port",
            &(net.base + 31).to_string(),
            "--admin-token-file",
        ])
        .arg(net.root.path().join("operator.token"));
    configure(&mut cmd);
    net.owner.0 = Some(cmd.stdin(Stdio::piped()).spawn()?);
    net.connect().await
}

pub(super) async fn get(net: &Network, path: &str) -> Result<Value> {
    Ok(net
        .client
        .get(format!("{}/api/{path}", net.web()))
        .headers(net.headers.clone())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

// Both fixtures read a standalone full node with no validator running.
// Match the exact ledger tip as well as the transaction at that tip.
pub(super) async fn outcome(
    net: &Network,
    hash: &str,
    expected: &str,
    #[cfg(all(feature = "admin", feature = "mcp"))] agent: &crate::agent::Agent,
) -> Result<Value> {
    let web = get(net, &format!("transactions/{hash}")).await?;
    assert_eq!(web["network_magic"], net.magic);
    assert_eq!(web["txid"], hash);
    assert_eq!(web["status"], expected);
    assert!(web["tracked_for_rebroadcast"].is_boolean());
    assert!(web["tip_hash"].as_str().is_some_and(|s| s.len() == 66));
    for hidden in ["sender", "exception", "script", "witnesses", "local_policy"] {
        assert!(web.get(hidden).is_none(), "unexpected {hidden}");
    }
    #[cfg(all(feature = "admin", feature = "mcp"))]
    {
        let batch = agent
            .call("neo_get_transaction_statuses", json!({"tx_hashes":[hash]}))
            .await?;
        assert_eq!(batch["network_magic"], net.magic);
        assert_eq!(batch["tip_hash"], web["tip_hash"]);
        assert_eq!(batch["current_height"], web["current_height"]);
        let rows = batch["statuses"].as_array().context("MCP statuses")?;
        assert_eq!(rows.len(), 1);
        for (field, value) in web.as_object().context("Web outcome")? {
            if field != "tip_hash" {
                assert_eq!(rows[0].get(field), Some(value), "Web/MCP {field}");
            }
        }
    }
    Ok(web)
}

async fn review(net: &Network, hash: &str, decision: Value, expected: StatusCode) -> Result<Value> {
    let response = net
        .client
        .post(format!("{}/api/mempool/review", net.web()))
        .headers(net.headers.clone())
        .json(&json!({"hash":hash,"decision":decision,"reason":NOTE}))
        .send()
        .await?;
    let status = response.status();
    let result = response.json::<Value>().await?;
    assert_eq!(status, expected, "{result}");
    if status.is_success() {
        assert_eq!(result["hash"], hash);
        assert_eq!(result["local_only"], true);
    }
    Ok(result)
}

async fn allow_model(net: &Network, allow: bool) -> Result<()> {
    let mut policy = get(net, "security/access").await?["policy"].clone();
    policy["allow_model_analysis"] = json!(allow);
    let token = Zeroizing::new(fs::read_to_string(net.root.path().join("operator.token"))?);
    net.client
        .put(format!("{}/api/security/access", net.web()))
        .headers(net.headers.clone())
        .header("x-neo-confirm", token.as_str())
        .json(&json!({"action":"set","policy":policy}))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

#[cfg(feature = "ai-diagnostics")]
async fn local_provider() -> Result<(String, tokio::sync::mpsc::Receiver<Value>)> {
    use axum::{Json, Router, routing::post};
    let (send, receive) = tokio::sync::mpsc::channel(8);
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let app=Router::new().route("/api/chat",post(move |Json(request):Json<Value>|{
        let send=send.clone();
        async move {
            let _=send.try_send(request);
            let content=json!({"checks":["local_policy"]});
            Json(json!({"message":{"content":content.to_string()},"prompt_eval_count":120,"eval_count":12}))
        }
    }));
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        hyper::server::conn::http1::Builder::new()
            .serve_connection(
                hyper_util::rt::TokioIo::new(stream),
                hyper_util::service::TowerToHyperService::new(app),
            )
            .await
            .unwrap();
    });
    Ok((
        format!(
            r#"
[diagnostics]
enabled=true
observe_only=true
audit_path="local-diagnostics.jsonl"
[diagnostics.model_provider]
kind="ollama"
endpoint="http://{address}/api/chat"
model="local-test"
[diagnostics.model_provider.limits]
max_retries=0
"#
        ),
        receive,
    ))
}

#[tokio::test]
#[ignore = "runs a disposable full node with Web and explorer"]
async fn local_review() -> Result<()> {
    let mut net = Network::init(1)?;
    let (hash, raw) = transfer::signed(&net)?;
    #[cfg(feature = "ai-diagnostics")]
    let (config, mut receive) = local_provider().await?;
    #[cfg(not(feature = "ai-diagnostics"))]
    let config = String::new();
    #[cfg(all(feature = "admin", feature = "mcp"))]
    let agents = agent_checks::Agents::new(&net)?;
    prepare(&net, &config)?;
    launch_with(&mut net, |cmd| {
        cmd.args(["--backend", "memory"]);
        #[cfg(all(feature = "admin", feature = "mcp"))]
        agents.configure(cmd);
    })
    .await?;
    net.rpc(1, "sendrawtransaction", json!([raw])).await?;
    let before = get(&net, "mempool").await?;
    assert_eq!(before["items"][0]["hash"], hash);
    assert_eq!(before["counts"]["verified"], 1);
    assert_eq!(before["model_configured"], cfg!(feature = "ai-diagnostics"));
    assert_eq!(before["model_allowed"], false);
    let detail = format!("mempool/transaction/{hash}");
    let tx = get(&net, &detail).await?;
    assert_eq!(tx["status"], "verified");
    assert_eq!(tx["council_candidate"], false);
    let simulate = || {
        net.client
            .post(format!("{}/api/mempool/simulate", net.web()))
            .headers(net.headers.clone())
            .json(&json!({"hash":hash}))
            .send()
    };
    let before_gas = gas_balance(&net, &tx["sender"]).await?;
    assert_ne!(before_gas, "0");
    let trial: Value = simulate().await?.error_for_status()?.json().await?;
    assert_eq!(trial["hash"], hash);
    assert_eq!(trial["height"], 0);
    assert_eq!(trial["verified"], true);
    assert_eq!(trial["read_only"], true);
    assert_eq!(trial["simulation"]["vmstate"], "HALT", "{trial}");
    assert_eq!(trial["simulation"]["rpc_gas_capped"], false);
    assert_eq!(gas_balance(&net, &tx["sender"]).await?, before_gas);
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([hash]));
    assert_eq!(net.lookup(&hash).await?["kind"], "missing");
    for seconds in [4, 901] {
        review(
            &net,
            &hash,
            json!({"action":"hold","seconds":seconds}),
            StatusCode::BAD_REQUEST,
        )
        .await?;
    }
    let hold = review(
        &net,
        &hash,
        json!({"action":"hold","seconds":900}),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(hold["outcome"], "held");
    let id = hold["id"].as_str().context("hold id")?;
    assert_eq!(simulate().await?.status(), StatusCode::CONFLICT);
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([]));
    ensure!(
        net.rpc(1, "sendrawtransaction", json!([raw]))
            .await
            .is_err(),
        "held hash re-admitted"
    );
    let held = get(&net, &detail).await?;
    assert_eq!(held["hold"]["reason"], NOTE);
    assert_eq!(held["hold"]["id"], id);
    assert_eq!(held["status"], "held");
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agents.preserve_web_hold(&net, &hash, id, None).await?;

    let advise = || {
        net.client
            .post(format!("{}/api/mempool/advise", net.web()))
            .headers(net.headers.clone())
            .json(&json!({"hash":hash}))
            .send()
    };
    assert_eq!(advise().await?.status(), StatusCode::FORBIDDEN);
    allow_model(&net, true).await?;
    #[cfg(feature = "ai-diagnostics")]
    {
        assert!(receive.try_recv().is_err(), "sent evidence before approval");
        let answer: Value = advise().await?.error_for_status()?.json().await?;
        assert_eq!(answer["advisory_only"], true);
        assert_eq!(answer["advice"], json!({"checks":["local_policy"]}));
        let req = receive.try_recv()?;
        let body = req.to_string();
        for private in [
            NOTE,
            &hash,
            &raw,
            tx["address"].as_str().context("address")?,
            tx["script_preview"].as_str().context("script")?,
        ] {
            assert!(!body.contains(private));
        }
        let evidence: Value =
            serde_json::from_str(req["messages"][1]["content"].as_str().context("evidence")?)?;
        assert!(
            evidence
                .as_object()
                .unwrap()
                .values()
                .all(|v| v.is_number() || v.is_boolean())
        );
        assert_eq!(evidence["held"], true);
        assert_eq!(evidence["verified"], false);
        assert_eq!(evidence["remaining_blocks"], 256);
    }
    #[cfg(not(feature = "ai-diagnostics"))]
    assert_eq!(advise().await?.status(), StatusCode::SERVICE_UNAVAILABLE);
    allow_model(&net, false).await?;
    assert_eq!(advise().await?.status(), StatusCode::FORBIDDEN);
    review(
        &net,
        &hash,
        json!({"action":"release","id":"0"}),
        StatusCode::CONFLICT,
    )
    .await?;
    assert_eq!(get(&net, &detail).await?["hold"]["id"], id);
    let released = review(
        &net,
        &hash,
        json!({"action":"release","id":id}),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(released["outcome"], "admitted");
    assert_eq!(get(&net, &detail).await?["status"], "verified");
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([hash]));
    review(
        &net,
        &hash,
        json!({"action":"release","id":id}),
        StatusCode::CONFLICT,
    )
    .await?;
    assert_eq!(net.lookup(&hash).await?["kind"], "missing");
    let renewed = review(
        &net,
        &hash,
        json!({"action":"hold","seconds":5}),
        StatusCode::OK,
    )
    .await?;
    assert_ne!(renewed["id"], id);
    review(
        &net,
        &hash,
        json!({"action":"release","id":id}),
        StatusCode::CONFLICT,
    )
    .await?;
    tokio::time::sleep(std::time::Duration::from_millis(5100)).await;
    // Expiry clears the decision, without automatically resubmitting.
    assert_eq!(get(&net, "mempool").await?["counts"]["held"], 0);
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([]));
    net.rpc(1, "sendrawtransaction", json!([raw])).await?;
    assert_eq!(get(&net, &detail).await?["status"], "verified");
    #[cfg(all(feature = "admin", feature = "mcp"))]
    let former_agent_id = agents.exercise(&net, &hash, &raw).await?;
    let blocked = review(
        &net,
        &hash,
        json!({"action":"hold_until_expiry"}),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(blocked["expires_at_block"], tx["valid_until_block"]);
    assert!(blocked["expires_at_ms"].is_null());
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agents
        .preserve_web_hold(
            &net,
            &hash,
            blocked["id"].as_str().context("height hold id")?,
            Some(&former_agent_id),
        )
        .await?;
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([]));
    ensure!(
        net.rpc(1, "sendrawtransaction", json!([raw]))
            .await
            .is_err(),
        "height-blocked hash re-admitted"
    );
    council::inspect_pending(
        &net,
        &tx,
        #[cfg(all(feature = "admin", feature = "mcp"))]
        &agents,
    )
    .await?;
    let released = review(
        &net,
        &hash,
        json!({"action":"release","id":blocked["id"]}),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(released["outcome"], "admitted");
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([hash]));
    assert_eq!(gas_balance(&net, &tx["sender"]).await?, before_gas);
    net.owner.shutdown()
}
