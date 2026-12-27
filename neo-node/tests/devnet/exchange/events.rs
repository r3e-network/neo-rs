//! Exercise the packaged node's independent event options on a private chain.
use super::{Gateway, Network, member, transfer};
use crate::ChildNode;
use anyhow::{Context, Result, ensure};
use axum::{Router, body::Bytes, http::HeaderMap, routing::post};
use neo_rpc_server::webhook::{
    DEFAULT_MAX_WEBHOOK_SKEW_SECS, WEBHOOK_SIGNATURE_HEADER, WEBHOOK_TIMESTAMP_HEADER,
    WebhookEnvelope, verify_webhook_signature,
};
use neo_wallets::KeyPair;
use reqwest::StatusCode;
use serde_json::json;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};

const TEST_SECRET: &str = "local-test-events";

fn decoded(headers: &HeaderMap, body: &Bytes) -> Result<WebhookEnvelope> {
    let ts = headers[WEBHOOK_TIMESTAMP_HEADER].to_str()?.parse()?;
    verify_webhook_signature(
        TEST_SECRET.as_bytes(),
        ts,
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        body,
        headers[WEBHOOK_SIGNATURE_HEADER].to_str()?,
        DEFAULT_MAX_WEBHOOK_SKEW_SECS,
    )?;
    let envelope: WebhookEnvelope = serde_json::from_slice(body)?;
    ensure!(envelope.timestamp_unix_secs == ts);
    Ok(envelope)
}

#[tokio::test]
#[ignore = "private chain with a local signed webhook receiver"]
async fn webhook_delivery_without_websocket() -> Result<()> {
    let mut net = Network::init(1)?;
    net.start().await?;
    net.ready(1, 0).await?;
    let api = Gateway::new(&net);
    let mut profile = api.profile();
    profile.push_str("enable_experimental_methods=true\n");
    profile.push_str("\n[tokens_tracker]\nenabled_trackers=['NEP-11','nep-17']\n");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/delivery", listener.local_addr()?);
    let command = || -> Result<Command> {
        let mut cmd = member::command_at(&net, "exchange", None, &profile, 0)?;
        cmd.env_remove("CREDENTIALS_DIRECTORY")
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .env("NEO_WEBHOOK_SECRET", TEST_SECRET)
            .env("NEO_WEBHOOK_URL", &url)
            .env("NEO_WEBHOOK_EVENTS", "notification, block_added")
            .env("NEO_WEBHOOK_ALLOW_PRIVATE", "yes");
        Ok(cmd)
    };
    for off in ["0", "false"] {
        let preflight = command()?
            .env("NEO_WEBHOOK_ALLOW_PRIVATE", off)
            .arg("--check-config")
            .stderr(Stdio::piped())
            .output()?;
        ensure!(
            !preflight.status.success(),
            "preflight accepted private target with {off}"
        );
        ensure!(
            String::from_utf8_lossy(&preflight.stderr).contains("invalid RPC event configuration")
        );
    }

    let (tx, mut rx) = mpsc::channel(128);
    let app = Router::new().route(
        "/delivery",
        post(move |headers: HeaderMap, body: Bytes| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(decoded(&headers, &body)).await;
                StatusCode::NO_CONTENT
            }
        }),
    );
    let receiver = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let io = hyper_util::rt::TokioIo::new(stream);
            let svc = hyper_util::service::TowerToHyperService::new(app.clone());
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });
    let check_ws = || {
        net.client
            .get(format!("{}/ws", api.url))
            .basic_auth("custody", Some(api.password.as_str()))
            .send()
    };
    let mut gateway = ChildNode(Some(command()?.env("NEO_WS_ENABLED", "0").spawn()?));
    member::state(&net, "running", 1).await?;
    assert_eq!(check_ws().await?.status(), StatusCode::NOT_FOUND);

    let destination = KeyPair::generate()?.get_script_hash();
    let (credit, raw) = transfer::fund(&net, destination, 12345)?;
    let preview = api
        .call(api.rpc("experimental_validaterawtransaction", json!([raw])))
        .await?;
    assert_eq!(preview["valid"], true, "{preview}");
    assert_eq!(preview["txid"], credit);
    assert_eq!(preview["simulation"]["vmstate"], "HALT");
    assert_eq!(
        api.call(api.rpc("getrawmempool", json!([]))).await?,
        json!([])
    );
    api.call(api.rpc("sendrawtransaction", json!([raw])))
        .await?;
    transfer::verify(&net, &credit).await?;
    let confirmed = net.lookup(&credit).await?;
    let block = net
        .lookup(
            confirmed["data"]["blockhash"]
                .as_str()
                .context("credit block")?,
        )
        .await?;
    let (fault, height) = api.verify_rolled_back_credit(destination).await?;
    api.reconcile(&destination.to_string(), &credit, &block["data"])
        .await?;
    // The node delivers each block before its contract notifications. Seeing
    // the next block bounds the negative check without a timing assumption.
    let mut credits = 0;
    timeout(Duration::from_secs(45), async {
        loop {
            let item = rx.recv().await.context("receiver stopped")??;
            assert_eq!(item.network, net.magic);
            assert_eq!(item.data["method"], item.event);
            let p = &item.data["params"];
            match item.event.as_str() {
                "block_added" if p["height"].as_u64().context("height")? > height => break,
                "block_added" => {}
                "notification" => {
                    assert_ne!(p["tx_hash"], fault, "a FAULT must not emit a deposit");
                    if p["tx_hash"] == credit && p["event_name"] == "Transfer" {
                        assert_eq!(p["block_hash"], confirmed["data"]["blockhash"]);
                        assert!(p["block_height"].is_u64() && p["notification_index"].is_u64());
                        credits += 1;
                    }
                }
                _ => anyhow::bail!("unexpected event {}", item.event),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(credits, 1);
    gateway.shutdown()?;

    // With no explicit switch, setting a webhook historically also installs
    // the route. A plain GET reaches the handler but lacks the WS upgrade.
    let mut gateway = ChildNode(Some(command()?.spawn()?));
    member::state(&net, "running", height).await?;
    assert_eq!(check_ws().await?.status(), StatusCode::BAD_REQUEST);
    gateway.shutdown()?;
    receiver.abort();
    net.owner.shutdown()
}
