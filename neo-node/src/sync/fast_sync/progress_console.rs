//! Exercise the bootstrap HTTP listener across both sides of the async/import boundary.

use super::super::{
    RangeDownload, download_parallel_ranges, fast_sync_http_client_builder, validate_http_url,
};
use super::{
    DownloadOptions, Phase, SyncKind, SyncProgress, TESTNET_MAGIC, TestHttpServer, Unit, md5_hex,
};
use crate::cli::NodeCli;
use crate::config::NodeConfig;
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);
const TOKEN: &str = "local-bootstrap-progress-test-token-only";

async fn overview(client: &reqwest::Client, base: &str) -> Result<Value> {
    let get = |path: &str| client.get(format!("{base}{path}")).bearer_auth(TOKEN);
    assert_eq!(get("/readyz").send().await?.status(), 503);
    assert_eq!(get("/api/config").send().await?.status(), 404);
    let view: Value = get("/api/overview")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(view["bootstrap"], true);
    assert_eq!(view["ready"], false);
    assert_eq!(view["capabilities"], json!({}));
    assert_eq!(view["snapshot"]["block_height"], Value::Null);
    Ok(view["snapshot"]["sync_progress"].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn bootstrap_console_tracks_download_and_remains_live_on_import_worker() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let system = neo_system::NeoSystem::new(neo_protocol::ProtocolSettings::testnet(), None, None)?;
    let progress = SyncProgress::node(TESTNET_MAGIC);
    system.add_service::<SyncProgress, _>(progress.clone())?;
    progress.begin(SyncKind::FastSync, Phase::Resolving);
    let attempt = progress.attempt();
    let address = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let cli = NodeCli {
        web: true,
        admin_bind: address.ip().to_string(),
        admin_port: Some(address.port()),
        admin_token: Some(TOKEN.into()),
        admin_policy_file: Some(dir.path().join("access.json")),
        ..Default::default()
    };
    let bound = crate::admin::prepare_admin(&cli, &NodeConfig::default(), None)?
        .unwrap()
        .bind()
        .await?;
    let web = bound.monitor(progress.clone(), TESTNET_MAGIC, None);
    let base = format!("http://{address}");
    let client = fast_sync_http_client_builder()
        .no_proxy()
        .timeout(LIMIT)
        .pool_max_idle_per_host(0)
        .build()?;
    assert_eq!(
        client
            .get(format!("{base}/api/overview"))
            .send()
            .await?
            .status(),
        401
    );

    // Either range may arrive first. Hold the second until the console has
    // observed exactly one committed segment, not the preallocated file size.
    let body = Arc::new(vec![42; 2048]);
    let digest = md5_hex(&body);
    let dest = dir.path().join("package.zip");
    let (release, wait) = mpsc::channel();
    let mut first = true;
    let server = TestHttpServer::serve_with(body.clone(), 2, true, move |_| {
        if !std::mem::take(&mut first) {
            wait.recv_timeout(LIMIT)
                .expect("console did not observe the first range");
        }
        None
    });
    validate_http_url(&server.url, "test package")?;
    let options = DownloadOptions {
        connections: 2,
        segment_bytes: 1024,
        min_parallel_bytes: 1,
    };
    let download = download_parallel_ranges(
        &client,
        &server.url,
        &dest,
        2048,
        Some(&digest),
        options,
        &progress,
    );
    let inspect = async {
        while !progress.snapshot().is_some_and(|event| event.done == 1024) {
            tokio::task::yield_now().await;
        }
        let event = overview(&client, &base).await?;
        assert_eq!(event["phase"], "downloading");
        assert_eq!(event["state"], "running");
        assert_eq!(event["unit"], "bytes");
        assert_eq!(event["done"], 1024);
        assert_eq!(event["total"], 2048);
        release.send(())?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, ()) = timeout(LIMIT, async { tokio::try_join!(download, inspect) }).await??;
    assert!(matches!(result, RangeDownload::Complete));

    // Poll the worker and probe in the same task. If the import runs inline
    // the probe cannot release it, and recv_timeout fails the test.
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, wait) = mpsc::channel();
    let worker = crate::sync::on_import_worker(&system, &dest, move |system, path| {
        assert_eq!(std::fs::read(path)?, *body);
        SyncProgress::of(system).update(Phase::CheckingLedger, Unit::Blocks, 1, Some(2));
        started.send(()).unwrap();
        wait.recv_timeout(LIMIT)?;
        Ok(())
    });
    let inspect = async {
        running.await?;
        let event = overview(&client, &base).await?;
        assert_eq!(event["phase"], "checking_ledger");
        assert_eq!(event["state"], "running");
        assert_eq!(event["done"], 1);
        assert_eq!(event["download"], json!({"done":2048,"total":2048}));
        release.send(())?;
        Ok::<_, anyhow::Error>(())
    };
    timeout(LIMIT, async { tokio::try_join!(worker, inspect) }).await??;
    attempt.complete();
    let bound = timeout(LIMIT, web.finish()).await??;
    let resumed = bound.monitor(progress, TESTNET_MAGIC, None);
    assert_eq!(overview(&client, &base).await?["state"], "completed");
    drop(timeout(LIMIT, resumed.finish()).await??);
    Ok(())
}
