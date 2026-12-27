//! Cross-check the read-only agent against the gateway's authenticated REST results.
use super::Gateway;
use crate::agent::Agent;
use anyhow::{Context, Result, bail};
use neo_execution::{GasToken, NativeContract};
use neo_primitives::UInt160;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) async fn pause(api: &Gateway<'_>, reader: &Agent, control: &Agent) -> Result<String> {
    let args = json!({"network_magic":api.net.magic, "seconds":300});
    reader
        .unavailable("neo_pause_readiness", args.clone())
        .await?;
    let pause = control.call("neo_pause_readiness", args).await?;
    assert_eq!(pause["readiness_paused"], true);
    let ready = reader.call("neo_get_readiness", json!({})).await?;
    assert_eq!(ready["readiness_paused"], true);
    assert_eq!(ready["http_status"], 503);
    assert_eq!(ready["draining"], false);
    let base = format!("http://127.0.0.1:{}", api.net.base + 33);
    let probe = api.net.client.get(format!("{base}/readyz")).send().await?;
    assert_eq!(probe.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body = probe.json::<Value>().await?;
    assert!(body["readiness_pause_ms"].as_u64().is_some_and(|n| n > 0));
    let live = api.net.client.get(format!("{base}/live")).send().await?;
    assert_eq!(live.status(), reqwest::StatusCode::OK);
    Ok(pause["pause_id"].as_str().context("pause ID")?.to_owned())
}

pub(super) async fn resume(
    api: &Gateway<'_>,
    reader: &Agent,
    control: &Agent,
    pause: &str,
) -> Result<()> {
    let args = json!({"network_magic":api.net.magic, "pause_id":pause});
    let result = control.call("neo_resume_readiness", args).await?;
    assert_eq!(result["readiness_paused"], false);
    // Index lag remains an independent reason to fail a probe.
    let report = reader.call("neo_get_readiness", json!({})).await?;
    assert_eq!(report["readiness_paused"], false);
    assert!(report.get("readiness_pause_ms").is_none());
    Ok(())
}

pub(super) async fn catalog(api: &Gateway<'_>, agent: &Agent) -> Result<()> {
    let listed = agent.list().await?;
    let tools = listed["tools"].as_array().context("agent tools")?;
    for name in [
        "neo_get_transaction_status",
        "neo_get_transaction_statuses",
        "neo_get_application_log",
        "neo_get_block_transfers",
        "neo_get_block_transfers_range",
        "neo_reconcile_nep17_balances",
        "neo_validate_raw_transaction",
        "neo_get_fee_info",
    ] {
        let mut matches = tools.iter().filter(|tool| tool["name"] == name);
        let tool = matches.next().with_context(|| format!("missing {name}"))?;
        assert_eq!(tool["annotations"]["readOnlyHint"], true, "{name}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{name}");
        assert!(matches.next().is_none(), "duplicate {name}");
    }
    let config = agent.call("neo_get_runtime_config", json!({})).await?;
    assert_eq!(config["role"], "exchange");
    assert_eq!(config["network_magic"], api.net.magic);
    assert_eq!(config["rpc"], true);
    assert_eq!(config["web"], false);
    assert_eq!(config["explorer"], false);
    let node = agent.call("neo_get_node_status", json!({})).await?;
    assert_eq!(node["local_rebroadcast"]["interval_secs"], 30);
    assert_eq!(node["local_rebroadcast"]["tracked"], 0);
    let rest = api.call(api.get("fees")).await?;
    let fees = agent.call("neo_get_fee_info", json!({})).await?;
    assert_eq!(fees["network_magic"], api.net.magic);
    for field in [
        "fee_per_byte",
        "exec_fee_factor_with_decimals",
        "exec_fee_factor_scale",
        "storage_price",
    ] {
        assert_eq!(fees[field], rest[field], "{field}");
    }
    Ok(())
}

pub(super) async fn wait_rebroadcast(
    agent: &Agent,
    ready: impl Fn(&Value) -> bool,
) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut seen = false;
        loop {
            match agent.call("neo_get_node_status", json!({})).await {
                Ok(node) => {
                    seen = true;
                    let relay = &node["local_rebroadcast"];
                    assert_eq!(relay["interval_secs"], 2);
                    if ready(relay) {
                        return Ok(relay.clone());
                    }
                }
                // RPC can answer before the Agent starts serving after a restart.
                Err(err)
                    if !seen
                        && err
                            .downcast_ref::<reqwest::Error>()
                            .is_some_and(|e| e.is_connect() || e.is_timeout()) => {}
                Err(err) => return Err(err),
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    })
    .await
    .context("waiting for the gateway's rebroadcast status")?
}

/// After a cold restart, first observe the worker with its only peer offline.
/// Reading the registration must not consume it before the peer reconnects.
pub(super) async fn offline_withdrawal(agent: &Agent, hash: &str, rest: &Value) -> Result<()> {
    let state = wait_rebroadcast(agent, |relay| {
        assert_eq!(relay["tracked"], 1);
        relay["last_cycle"]["result"] == "no_peers"
    })
    .await?;
    assert_eq!(state["worker"]["state"], "running");
    assert_eq!(state["last_cycle"]["peers"], 0);
    assert_eq!(state["last_cycle"]["queued"], 0);
    let tx = agent
        .call("neo_get_transaction_status", json!({"tx_hash":hash}))
        .await?;
    for field in [
        "status",
        "valid_until_block",
        "blocks_until_expiry",
        "tracked_for_rebroadcast",
    ] {
        assert_eq!(tx[field], rest[field], "{field}");
    }
    Ok(())
}

pub(super) async fn preflight(
    agent: &Agent,
    raw: &str,
    rest: &Value,
    simulate: bool,
) -> Result<()> {
    let check = agent
        .call(
            "neo_validate_raw_transaction",
            json!({"tx":raw,"simulate":simulate}),
        )
        .await?;
    for key in [
        "txid",
        "valid",
        "verify_result",
        "already_in_mempool",
        "already_confirmed",
        "firewall_blocked",
        "network_fee",
        "system_fee",
        "valid_until_block",
    ] {
        assert_eq!(check[key], rest[key], "agent preflight {key}");
    }
    assert!(check.get("tx").is_none());
    if simulate {
        assert_eq!(check["simulation"]["timed_out"], false);
        assert_eq!(
            check["simulation"]["vmstate"],
            rest["simulation"]["vmstate"]
        );
        assert_eq!(
            check["simulation"]["execution_outcome"],
            rest["simulation"]["vmstate"]
        );
    } else {
        assert_eq!(check.get("simulation"), Some(&Value::Null));
    }
    Ok(())
}

pub(super) async fn confirmed(
    api: &Gateway<'_>,
    agent: &Agent,
    recipient: &str,
    hash: &str,
    rest: &Value,
    scan: &Value,
) -> Result<()> {
    let tx = json!({"tx_hash":hash});
    let status = agent.call("neo_get_transaction_status", tx.clone()).await?;
    assert_eq!(status["network_magic"], api.net.magic);
    assert_eq!(status["txid"], hash);
    for key in [
        "status",
        "blockhash",
        "blockindex",
        "vmstate",
        "state_root_validated",
        "tracked_for_rebroadcast",
        "transaction_available",
    ] {
        assert_eq!(status[key], rest[key], "agent confirmation {key}");
    }
    // Each call observes its own tip, even while both refer to the same block.
    let height = status["blockindex"]
        .as_u64()
        .context("agent block height")?;
    let tip = status["current_height"].as_u64().context("agent tip")?;
    assert!(tip >= height);
    assert_eq!(status["confirmations"], tip - height + 1);

    let mut filter = json!({"block":rest["blockhash"],"address":recipient,"verified_only":scan["verified_only"]});
    if scan["verified_only"] == true {
        filter["assets"] = json!([scan["nep17_transfers"][0]["asset"]]);
    }
    let events = agent.call("neo_get_block_transfers", filter).await?;
    for key in [
        "blockhash",
        "index",
        "faulted_tx_count",
        "verified_only",
        "nep17_transfers",
        "nep11_transfers",
    ] {
        assert_eq!(events[key], scan[key], "agent deposit scan {key}");
    }

    let logs = api
        .call(api.get(&format!("blocks/{height}/applicationlogs")))
        .await?;
    assert_eq!(logs["blockhash"], status["blockhash"]);
    let entry = logs["transactions"]
        .as_array()
        .context("block logs")?
        .iter()
        .find(|record| record["txid"] == hash)
        .context("missing REST receipt")?;
    let receipt = agent.call("neo_get_application_log", tx).await?;
    assert_eq!(receipt["txid"], hash);
    let execution = &receipt["executions"][0];
    assert_eq!(execution["vmstate"], status["vmstate"]);
    assert_eq!(
        execution["gasconsumed"],
        entry["log"]["executions"][0]["gasconsumed"]
    );
    assert!(execution.get("stack").is_none());
    if status["vmstate"] == "HALT" {
        let event = &events["nep17_transfers"][0];
        let i = usize::try_from(
            event["notification_index"]
                .as_u64()
                .context("notification index")?,
        )?;
        let note = &execution["notifications"][i];
        assert_eq!(note["contract"], event["asset"]);
        assert_eq!(note["eventname"]["taint"], "untrusted_onchain_data");
        assert_eq!(note["eventname"]["content"], "Transfer");
        assert!(note.get("state").is_none());
    } else {
        assert_eq!(status["vmstate"], "FAULT");
        assert_eq!(events["nep17_transfers"], json!([]));
    }
    Ok(())
}

pub(super) async fn batch(
    api: &Gateway<'_>,
    agent: &Agent,
    hash: &str,
    fault: &Value,
) -> Result<()> {
    let halt = agent
        .call("neo_get_transaction_status", json!({"tx_hash":hash}))
        .await?;
    assert_eq!(halt["vmstate"], "HALT");
    assert_eq!(fault["vmstate"], "FAULT");
    // Reverse block order to catch accidental sorting in the batched lookup.
    let report = agent
        .call(
            "neo_get_transaction_statuses",
            json!({"tx_hashes":[fault["txid"], hash]}),
        )
        .await?;
    assert_eq!(report["network_magic"], api.net.magic);
    assert_eq!(report["mempool_atomic"], false);
    assert_eq!(report["not_found_scope"], "local_only");
    let tip = report["current_height"].as_u64().context("batch tip")?;
    let tip_hash = api.call(api.rpc("getblockhash", json!([tip]))).await?;
    assert_eq!(report["tip_hash"], tip_hash);
    let rows = report["statuses"].as_array().context("batch statuses")?;
    assert_eq!(rows.len(), 2);
    for (row, single) in rows.iter().zip([fault, &halt]) {
        let height = single["blockindex"]
            .as_u64()
            .context("transaction height")?;
        // New blocks can be committed between the individual and batch reads.
        assert!(tip >= single["current_height"].as_u64().context("single tip")?);
        assert!(tip >= height);
        let mut expected = single.clone();
        expected["current_height"] = json!(tip);
        expected["confirmations"] = json!(tip - height + 1);
        assert_eq!(row, &expected);
    }
    Ok(())
}

pub(super) async fn balances(agent: &Agent, recipient: &str, rest: &Value) -> Result<()> {
    let mut first = None;
    for _ in 0..30 {
        let report = agent
            .call(
                "neo_reconcile_nep17_balances",
                json!({"addresses":[recipient]}),
            )
            .await?;
        if report["height_consistent"] == false {
            first.get_or_insert(report);
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(report["height_consistent"], true);
        assert_eq!(report["tracker_binding_verified"], true);
        assert_eq!(report["tracker_indexed_height"], report["blockindex"]);
        assert_eq!(report.get("nep17_balance_gap"), Some(&Value::Null));
        let account = &report["accounts"][0];
        assert_eq!(account["scripthash"], recipient);
        let deadline = account["metadata_timed_out"] == true
            && account["balances_complete"] == false
            && account["balance"] == json!([]);
        if deadline {
            first.get_or_insert(report);
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let height = report["blockindex"]
            .as_u64()
            .context("agent balance height")?;
        let earlier = rest["blockindex"].as_u64().context("REST balance height")?;
        assert!(height >= earlier);
        if height == earlier {
            assert_eq!(report["blockhash"], rest["blockhash"]);
        }
        assert_eq!(account["balances_complete"], true);
        assert_eq!(account["metadata_timed_out"], false);
        let rows = account["balance"].as_array().context("agent balances")?;
        assert_eq!(rows.len(), 1);
        let expected = &rest["accounts"][0]["balance"][0];
        for key in ["assethash", "amount", "lastupdatedblock", "decimals"] {
            assert_eq!(rows[0][key], expected[key], "agent balance {key}");
        }
        for key in ["symbol", "name"] {
            assert_eq!(rows[0][key]["taint"], "untrusted_onchain_data");
            assert_eq!(rows[0][key]["content"], expected[key]);
        }
        return Ok(());
    }
    bail!("agent balances did not converge, first sample {first:?}")
}

/// Exercise the operator's actual Python client before and after the gateway
/// restarts. The hermetic workflow supplies its interpreter, direct Rust-only
/// runs still check the MCP response against authenticated REST.
pub(super) fn scan_page(
    agent: &Agent,
    magic: u32,
    recipient: UInt160,
    from: u64,
    to: u64,
    previous: &str,
    expect_match: bool,
) -> Result<Option<Value>> {
    let Some(python) = std::env::var_os("NEO_TEST_AGENT_PYTHON") else {
        return Ok(None);
    };
    let mut cmd = std::process::Command::new(python);
    cmd.args(["-B", "scripts/agent_scan.py"]);
    agent.configure_script(&mut cmd);
    let output = cmd
        .arg("--network-magic")
        .arg(magic.to_string())
        .arg("--asset")
        .arg(GasToken::new().hash().to_string())
        .arg("--recipient")
        .arg(recipient.to_string())
        .arg("--from-height")
        .arg(from.to_string())
        .arg("--to-height")
        .arg(to.to_string())
        .arg("--previous-hash")
        .arg(previous)
        .output()?;
    let page: Value = serde_json::from_slice(&output.stdout).context("read Agent scan page")?;
    if expect_match {
        assert!(output.status.success(), "{page}");
        assert_eq!(page["result"], "complete");
        assert_eq!(page["from"], from);
        assert_eq!(page["to"], to);
        assert_eq!(page["checkpoint"]["height"], to);
    } else {
        assert_eq!(output.status.code(), Some(1), "{page}");
        assert_eq!(
            page,
            json!({"result":"uncertain","reason":"block_mismatch"})
        );
    }
    Ok(Some(page))
}

/// Reopen the operator's SQLite file for every command. Only sync gets Agent
/// access. The business consumer works while the entire gateway is offline.
pub(super) struct Outbox {
    python: std::ffi::OsString,
    db: std::path::PathBuf,
    initial: Vec<String>,
    checkpoint: Value,
    event: Value,
    receiver: tokio::net::TcpListener,
}

impl Outbox {
    fn command(&self, action: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new(&self.python);
        cmd.args(["-B", "scripts/agent_outbox.py", action, "--db"])
            .arg(&self.db);
        cmd
    }

    fn read(command: &mut std::process::Command) -> Result<Value> {
        let output = command.output().context("run business connector")?;
        let report: Value = serde_json::from_slice(&output.stdout).context("Agent outbox JSON")?;
        assert!(
            output.status.success(),
            "Agent outbox failed: {}",
            report["reason"]
        );
        Ok(report)
    }

    fn sync(&self, agent: &Agent, to: u64) -> Result<Value> {
        let mut cmd = self.command("sync");
        agent.configure_script(&mut cmd);
        Self::read(
            cmd.args(&self.initial)
                .arg("--to-height")
                .arg(to.to_string()),
        )
    }

    pub(super) async fn capture(
        api: &Gateway<'_>,
        agent: &Agent,
        parent: &str,
        page: &Value,
    ) -> Result<Self> {
        let from = page["from"].as_u64().context("deposit height")?;
        let recipient = page["recipient"].as_str().context("scan recipient")?;
        let gas = GasToken::new().hash().to_string();
        let mut feed = Self {
            python: std::env::var_os("NEO_TEST_AGENT_PYTHON").context("outbox interpreter")?,
            db: api.net.root.path().join("exchange-receipts.sqlite"),
            initial: vec![
                format!("--network-magic={}", api.net.magic),
                format!("--recipient={recipient}"),
                format!("--asset={gas}"),
                format!("--from-height={from}"),
                format!("--previous-hash={parent}"),
                "--min-confirmations=1".into(),
            ],
            checkpoint: page["checkpoint"].clone(),
            event: Value::Null,
            receiver: tokio::net::TcpListener::bind("127.0.0.1:0").await?,
        };
        let committed = feed.sync(agent, from)?;
        assert_eq!(committed["result"], "complete");
        assert_eq!(committed["candidate_count"], 1);
        assert_eq!(committed["checkpoint"], feed.checkpoint);
        assert_eq!(committed["scanned"], true);
        // A single JSON value is also exactly one exported candidate. A second
        // JSONL record would fail parsing instead of being silently ignored.
        let event = Self::read(&mut feed.command("export"))?;
        assert_eq!(event["network_magic"], api.net.magic);
        assert_eq!(event["recipient"], recipient);
        assert_eq!(event["asset"], gas);
        for field in [
            "blockindex",
            "blockhash",
            "txid",
            "execution_index",
            "notification_index",
            "amount",
        ] {
            assert_eq!(event[field], page["candidates"][0][field], "{field}");
        }
        let tip = committed["current_height"].as_u64().context("outbox tip")?;
        assert!(tip >= from);
        assert_eq!(event["confirmations"], tip - from + 1);
        assert_eq!(event["event_id"].as_str().context("event ID")?.len(), 64);
        feed.event = event;
        let idle = feed.sync(agent, from)?;
        assert_eq!(idle["result"], "idle");
        assert_eq!(idle["candidate_count"], 0);
        assert_eq!(idle["pending"], 1);
        assert_eq!(idle["checkpoint"], feed.checkpoint);
        feed.deliver(false).await?;
        Ok(feed)
    }

    pub(super) fn pending_offline(&self) -> Result<()> {
        let state = Self::read(&mut self.command("status"))?;
        assert_eq!(state["result"], "status");
        assert_eq!(state["checkpoint"], self.checkpoint);
        assert_eq!(state["pending"], 1);
        assert_eq!(state["acked"], 0);
        assert_eq!(Self::read(&mut self.command("export"))?, self.event);
        Ok(())
    }

    pub(super) fn resume(&mut self, agent: &Agent, to: u64, page: &Value) -> Result<()> {
        let report = self.sync(agent, to)?;
        assert_eq!(report["result"], "complete");
        assert_eq!(report["candidate_count"], 0);
        assert_eq!(report["pending"], 1);
        assert_eq!(report["checkpoint"], page["checkpoint"]);
        self.checkpoint = report["checkpoint"].clone();
        Ok(())
    }

    // The receiver durably saves one event. Its first 204 omits the required
    // ACK. Accept only a replay of that exact event after the gateway restart.
    async fn deliver(&self, retry: bool) -> Result<()> {
        use axum::response::IntoResponse;
        use http_body_util::BodyExt;
        use std::io::Write;

        let inbox = self.db.with_extension("inbox.json");
        assert_eq!(inbox.try_exists()?, retry);
        let receive = async {
            let (stream, _) = self.receiver.accept().await?;
            let handler = hyper::service::service_fn(
                |request: hyper::Request<hyper::body::Incoming>| async {
                    assert_eq!(request.method(), hyper::Method::POST);
                    assert_eq!(request.uri().path(), "/receipts");
                    assert_eq!(request.headers()["content-type"], "application/json");
                    let body = request.into_body().collect().await?.to_bytes();
                    let batch: Value = serde_json::from_slice(&body)?;
                    assert_eq!(batch, json!({"events":[self.event]}));
                    let response = if inbox.try_exists()? {
                        let saved: Value = serde_json::from_slice(&std::fs::read(&inbox)?)?;
                        assert_eq!(saved, batch);
                        axum::Json(json!({"ack":[saved["events"][0]["event_id"]]})).into_response()
                    } else {
                        let mut record = std::fs::File::create_new(&inbox)?;
                        record.write_all(&body)?;
                        record.sync_all()?;
                        axum::http::StatusCode::NO_CONTENT.into_response()
                    };
                    Ok::<_, anyhow::Error>(response)
                },
            );
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), handler)
                .await
                .context("business receipt receiver")
        };
        let url = format!("http://{}/receipts", self.receiver.local_addr()?);
        let send = async {
            tokio::process::Command::from(self.command("deliver"))
                .args(["--url", &url])
                .kill_on_drop(true)
                .output()
                .await
                .context("deliver pending receipt")
        };
        let (_, output) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(receive, send)
        })
        .await
        .context("local receipt delivery timed out")??;
        let report: Value = serde_json::from_slice(&output.stdout).context("delivery report")?;
        if retry {
            assert!(output.status.success());
            assert_eq!(report["result"], "acked");
            assert_eq!(report["checkpoint"], self.checkpoint);
            assert_eq!(report["pending"], 0);
            assert_eq!(report["acked"], 1);
            assert_eq!(Self::read(&mut self.command("status"))?["pending"], 0);
        } else {
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(
                report,
                json!({"result":"uncertain", "reason":"invalid_ack"})
            );
        }
        Ok(())
    }

    pub(super) async fn ack_offline(mut self) -> Result<()> {
        self.pending_offline()?;
        // Exercise both delivery modes from the same closed, pending SQLite file.
        let manual = self.db.with_extension("manual.sqlite");
        std::fs::copy(&self.db, &manual)?;
        self.deliver(true).await?;
        self.db = manual;
        self.pending_offline()?;
        let id = self.event["event_id"].as_str().context("stored event ID")?;
        for _ in 0..2 {
            let ack = Self::read(self.command("ack").args(["--event-id", id]))?;
            assert_eq!(ack["result"], "acked");
            assert_eq!(ack["checkpoint"], self.checkpoint);
            assert_eq!(ack["pending"], 0);
            assert_eq!(ack["acked"], 1);
        }
        let empty = self.command("export").output()?;
        assert!(empty.status.success() && empty.stdout.is_empty());
        Ok(())
    }
}
