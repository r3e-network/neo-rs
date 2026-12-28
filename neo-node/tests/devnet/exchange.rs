//! A zero-wallet gateway relays an externally signed transfer to a separate
//! validator, then reconciles the receipt against its own two durable indexes.
use super::{Network, member, transfer};
use anyhow::{Context, Result, bail, ensure};
use neo_cryptography::Hex;
use neo_execution::{GasToken, NativeContract};
use neo_primitives::UInt160;
use neo_protocol::contract_scripts::get_bft_address;
use neo_vm::OpCode;
use neo_wallets::KeyPair;
use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::sleep;
use zeroize::Zeroizing;

#[cfg(all(feature = "admin", feature = "mcp"))]
#[path = "exchange/agent_checks.rs"]
mod agent_checks;
#[path = "exchange/events.rs"]
mod events;
#[path = "exchange/indexed.rs"]
mod indexed;

struct Gateway<'a> {
    net: &'a Network,
    url: String,
    password: Zeroizing<String>,
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agent: Option<super::agent::Agent>,
}

impl<'a> Gateway<'a> {
    fn new(net: &'a Network) -> Self {
        Self {
            net,
            url: format!("http://127.0.0.1:{}", net.base + 34),
            password: Zeroizing::new(Hex::encode(neo_primitives::random::random_array::<32>())),
            #[cfg(all(feature = "admin", feature = "mcp"))]
            agent: None,
        }
    }

    fn monitored(net: &'a Network) -> Result<Self> {
        Ok(Self {
            #[cfg(all(feature = "admin", feature = "mcp"))]
            agent: Some(super::agent::Agent::new(net)?),
            ..Self::new(net)
        })
    }

    fn command(&self, profile: &str) -> Result<std::process::Command> {
        let cmd = member::command_at(self.net, "exchange", None, profile, 0)?;
        #[cfg(all(feature = "admin", feature = "mcp"))]
        if let Some(agent) = &self.agent {
            let mut cmd = cmd;
            agent.configure(&mut cmd);
            return Ok(cmd);
        }
        Ok(cmd)
    }

    fn launch(&self, profile: &str) -> Result<super::ChildNode> {
        Ok(super::ChildNode(Some(self.command(profile)?.spawn()?)))
    }

    fn profile(&self) -> Zeroizing<String> {
        Zeroizing::new(format!(
            r#"
[rpc]
bind_address="127.0.0.1"
port={}
rpc_user="custody"
rpc_pass="{}"
"#,
            self.net.base + 34,
            self.password.as_str(),
        ))
    }

    fn rpc(&self, method: &str, params: Value) -> RequestBuilder {
        self.net
            .client
            .post(&self.url)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
    }

    fn get(&self, endpoint: &str) -> RequestBuilder {
        self.net
            .client
            .get(format!("{}/api/v1/{endpoint}", self.url))
    }

    fn post(&self, endpoint: &str, body: Value) -> RequestBuilder {
        self.net
            .client
            .post(format!("{}/api/v1/{endpoint}", self.url))
            .json(&body)
    }

    async fn call(&self, request: RequestBuilder) -> Result<Value> {
        let mut reply: Value = request
            .basic_auth("custody", Some(self.password.as_str()))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            reply.get("result").is_some(),
            "exchange RPC failed: {}",
            reply["error"]
        );
        Ok(reply["result"].take())
    }

    async fn verify_rolled_back_credit(&self, recipient: UInt160) -> Result<(String, u64)> {
        // The native transfer runs before ABORT. Neither the event scanner
        // nor the token index may credit a reverted execution.
        let payer = get_bft_address(&[transfer::committee(self.net)?.remove(0).0]);
        let mut tx = transfer::unsigned(payer, recipient, 67890)?;
        let mut script = tx.script().to_vec();
        script.push(OpCode::ABORT as u8);
        tx.set_script(script);
        tx.set_nonce(0x12345679);
        transfer::sign_payer(self.net, &mut tx)?;
        let (hash, raw) = transfer::wire(&tx)?;
        let preview = self
            .call(self.post("transactions/validate", json!({"tx":raw})))
            .await
            .context("preflight before reverted transfer")?;
        assert_eq!(preview["verify_result"], "Succeed");
        assert_eq!(preview["valid"], false);
        assert_eq!(preview["simulation"]["vmstate"], "FAULT");
        assert_eq!(preview["simulation"]["timed_out"], false);
        #[cfg(all(feature = "admin", feature = "mcp"))]
        if let Some(agent) = &self.agent {
            agent_checks::preflight(agent, &raw, &preview, true).await?;
        }

        // A block can contain such a transaction from a different client.
        self.net.rpc(1, "sendrawtransaction", json!([raw])).await?;
        for _ in 0..60 {
            let result = self
                .call(self.get(&format!("transactions/{hash}/status")))
                .await?;
            if result["status"] == "confirmed" {
                assert_eq!(result["vmstate"], "FAULT");
                transfer::check_execution(self.net, &hash, "FAULT").await?;
                let height = result["blockindex"].as_u64().context("faulted block")?;
                member::state(self.net, "running", height).await?;
                let scan = self
                    .call(self.get(&format!("blocks/{height}/transfers?address={recipient}")))
                    .await?;
                assert_eq!(scan["faulted_tx_count"], 1);
                assert_eq!(scan["nep17_transfers"], json!([]));
                #[cfg(all(feature = "admin", feature = "mcp"))]
                if let Some(agent) = &self.agent {
                    agent_checks::confirmed(
                        self,
                        agent,
                        &recipient.to_string(),
                        &hash,
                        &result,
                        &scan,
                    )
                    .await?;
                }
                return Ok((hash, height));
            }
            sleep(Duration::from_millis(500)).await;
        }
        bail!("the validator's reverted transfer did not reach the exchange")
    }

    async fn reconcile(&self, recipient: &str, hash: &str, block: &Value) -> Result<()> {
        let height = block["index"].as_u64().context("confirmed height")?;
        let live = member::state(self.net, "running", height).await?;
        assert_eq!(live["indexes_caught_up"], true);
        let status = self
            .call(self.get(&format!("transactions/{hash}/status")))
            .await?;
        assert_eq!(status["status"], "confirmed");
        assert_eq!(status["vmstate"], "HALT");
        assert_eq!(status["execution_evidence"], "consistent");
        assert_eq!(status["tracked_for_rebroadcast"], false);
        assert_eq!(status["blockhash"], block["hash"]);
        assert_eq!(status["blockindex"], height);
        // No state validators were designated on this private chain.
        assert_eq!(status["state_root_validated"], false);
        let gas = GasToken::new().hash().to_string();
        let filter = format!("asset={gas}&address={recipient}&verified_only=true");
        let single = self
            .call(self.get(&format!("blocks/{height}/transfers?{filter}")))
            .await?;
        let range = self
            .call(self.get(&format!(
                "blocks/transfers?from={height}&to={height}&{filter}"
            )))
            .await?;
        assert_eq!(single["blockhash"], block["hash"]);
        assert_eq!(single["previousblockhash"], block["previousblockhash"]);
        assert_eq!(
            single["nep17_transfers"],
            range["blocks"][0]["nep17_transfers"]
        );
        let transfers = single["nep17_transfers"]
            .as_array()
            .context("transfer list")?;
        assert_eq!(transfers.len(), 1, "{single}");
        let credit = &transfers[0];
        assert_eq!(credit["txid"], hash);
        assert_eq!(credit["to_hash"], recipient);
        assert_eq!(credit["amount"], "12345");
        assert_eq!(credit["asset"], gas);
        assert_eq!(credit["asset_standard_verified"], true);
        #[cfg(all(feature = "admin", feature = "mcp"))]
        if let Some(agent) = &self.agent {
            agent_checks::confirmed(self, agent, recipient, hash, &status, &single).await?;
        }
        let history = self
            .call(self.rpc("getnep17transfers", json!([recipient])))
            .await?;
        let received = history["received"].as_array().context("received list")?;
        assert_eq!(received.len(), 1, "{history}");
        assert_eq!(received[0]["txhash"], hash);
        assert_eq!(received[0]["amount"], credit["amount"]);
        // The chain and token snapshots may straddle a new block. A caller
        // must retry an inconsistent result before using its amounts.
        let mut first_timeout = None;
        for _ in 0..30 {
            let started = std::time::Instant::now();
            let report = self
                .call(self.post("reconcile/balances", json!({"addresses":[recipient]})))
                .await?;
            if report["height_consistent"] == true {
                assert_eq!(report["tracker_binding_verified"], true, "{report}");
                assert_eq!(report["blockindex"], report["tracker_indexed_height"]);
                assert!(report["blockindex"].as_u64().is_some_and(|i| i >= height));
                let account = &report["accounts"][0];
                assert_eq!(account["scripthash"], recipient);
                // This account holds only GAS. Only a reported VM deadline
                // can explain a retryable omission on a matching snapshot.
                if account["metadata_timed_out"] == true
                    && account["balances_complete"] == false
                    && account["balance"] == json!([])
                {
                    if first_timeout.is_none() {
                        let elapsed = started.elapsed();
                        eprintln!("exchange metadata deadline after {elapsed:?} {report}");
                        first_timeout = Some(report);
                    }
                    sleep(Duration::from_millis(200)).await;
                    continue;
                }
                if account["balances_complete"] != true {
                    let elapsed = started.elapsed();
                    let legacy = self
                        .call(self.rpc("getnep17balances", json!([recipient])))
                        .await;
                    let symbol = self
                        .call(self.rpc("invokefunction", json!([gas, "symbol", []])))
                        .await;
                    bail!(
                        "incomplete exchange balances after {elapsed:?} {report}, getnep17balances {legacy:?}, GAS symbol {symbol:?}"
                    );
                }
                assert_eq!(account["metadata_timed_out"], false, "{report}");
                assert_eq!(account["balance"][0]["assethash"], gas, "{report}");
                assert_eq!(account["balance"][0]["amount"], credit["amount"]);
                assert_eq!(account["balance"][0]["lastupdatedblock"], height);
                #[cfg(all(feature = "admin", feature = "mcp"))]
                if let Some(agent) = &self.agent {
                    agent_checks::balances(agent, recipient, &report).await?;
                }
                return Ok(());
            }
            sleep(Duration::from_millis(200)).await;
        }
        bail!("exchange balances failed to converge, first metadata timeout {first_timeout:?}")
    }
}

#[cfg(all(feature = "admin", feature = "mcp"))]
impl super::agent::Agent {
    async fn verify_transfer_range(
        &self,
        api: &Gateway<'_>,
        recipient: UInt160,
        hash: &str,
        block: &Value,
        fault: &Value,
    ) -> Result<()> {
        let first = block["index"].as_u64().context("HALT height")?;
        let last = fault["blockindex"].as_u64().context("FAULT height")?;
        assert!(first < last);
        let gas = GasToken::new().hash().to_string();
        let recipient = recipient.to_string();
        // The two submitted transactions need not be in adjacent blocks.
        let mut previous = block["previousblockhash"].clone();
        for from in (first..=last).step_by(64) {
            let to = last.min(from + 63);
            let tail = api.call(api.rpc("getblockhash", json!([to]))).await?;
            for filtered in [false, true] {
                let mut path = format!("blocks/transfers?from={from}&to={to}");
                let mut args = json!({"from":from,"to":to});
                if filtered {
                    path.push_str(&format!(
                        "&asset={gas}&address={recipient}&verified_only=true"
                    ));
                    args["assets"] = json!([gas]);
                    args["address"] = json!(recipient);
                    args["verified_only"] = json!(true);
                }
                let rest = api.call(api.get(&path)).await?;
                let scan = self.call("neo_get_block_transfers_range", args).await?;
                assert_eq!(scan["network_magic"], api.net.magic);
                assert_eq!(scan["from"], from);
                assert_eq!(scan["to"], to);
                assert_eq!(scan["block_count"], to - from + 1);
                assert_eq!(scan["verified_only"], filtered);
                assert_eq!(scan["faulted_tx_count"], u64::from(to == last));
                for field in [
                    "asset_filter",
                    "address_filter",
                    "tx_count",
                    "faulted_tx_count",
                ] {
                    assert_eq!(scan[field], rest[field], "range {field}");
                }
                let tip = scan["current_height"].as_u64().context("Agent tip")?;
                let rest_tip = rest["current_height"].as_u64().context("REST tip")?;
                assert!(tip >= to && rest_tip >= to);
                let tip_hash = api.call(api.rpc("getblockhash", json!([tip]))).await?;
                assert_eq!(scan["tip_hash"], tip_hash);
                let rows = scan["blocks"].as_array().context("Agent range")?;
                assert_eq!(rows.len(), usize::try_from(to - from + 1)?);
                for (offset, row) in rows.iter().enumerate() {
                    let height = from + u64::try_from(offset)?;
                    assert_eq!(row["index"], height);
                    let parent = if offset == 0 {
                        &previous
                    } else {
                        &rows[offset - 1]["blockhash"]
                    };
                    assert_eq!(&row["previousblockhash"], parent);
                    // Compare every receipt field at the respective snapshot heights.
                    let mut expected = rest["blocks"][offset].clone();
                    assert_eq!(expected["confirmations"], rest_tip - height + 1);
                    expected["confirmations"] = json!(tip - height + 1);
                    assert_eq!(row, &expected);
                    let events = row["nep17_transfers"].as_array().context("NEP-17 events")?;
                    assert!(events.iter().all(|e| e["txid"] != fault["txid"]));
                    if height == last {
                        assert_eq!(row["blockhash"], fault["blockhash"]);
                        assert_eq!(row["faulted_tx_count"], 1);
                    }
                    if filtered {
                        assert_eq!(row["nep11_transfers"], json!([]));
                        assert_eq!(events.len(), usize::from(height == first));
                        if height == first {
                            assert_eq!(row["blockhash"], block["hash"]);
                            assert_eq!(events[0]["txid"], hash);
                            assert_eq!(events[0]["to_hash"], recipient);
                            assert_eq!(events[0]["asset"], gas);
                            assert_eq!(events[0]["asset_standard_verified"], true);
                            assert_eq!(events[0]["trigger"], "Application");
                            assert_eq!(events[0]["execution_index"], 0);
                            assert!(events[0]["notification_index"].as_u64().is_some());
                            assert_eq!(events[0]["amount"], "12345");
                        }
                    }
                }
                assert_eq!(rows.last().context("page tail")?["blockhash"], tail);
            }
            previous = tail;
        }
        Ok(())
    }

    fn verify_receipts(
        &self,
        magic: u32,
        recipient: UInt160,
        hash: &str,
        block: &Value,
        fault: &str,
    ) -> Result<()> {
        let Some(python) = std::env::var_os("NEO_TEST_AGENT_PYTHON") else {
            return Ok(());
        };
        let asset = GasToken::new().hash().to_string();
        for (tx, amount, code) in [(hash, "12345", 0), (fault, "67890", 2)] {
            let mut cmd = std::process::Command::new(&python);
            cmd.args(["-B", "scripts/agent_receipt.py"]);
            self.configure_script(&mut cmd);
            cmd.arg("--network-magic")
                .arg(magic.to_string())
                .arg("--recipient")
                .arg(recipient.to_string())
                .args(["--asset", &asset, "--tx", tx, "--amount", amount]);
            for attempt in 1..=3 {
                let output = cmd.output()?;
                let report: Value =
                    serde_json::from_slice(&output.stdout).context("read Agent receipt output")?;
                // Only retry a read that crossed a new block boundary.
                if attempt < 3
                    && output.status.code() == Some(1)
                    && report["result"] == "uncertain"
                    && report["reason"] == "tip_changed"
                {
                    continue;
                }
                assert_eq!(output.status.code(), Some(code), "{report}");
                assert_eq!(report["txid"], tx);
                if code == 0 {
                    assert_eq!(report["result"], "matched");
                    assert_eq!(report["vmstate"], "HALT");
                    assert_eq!(report["network_magic"], magic);
                    assert_eq!(report["blockhash"], block["hash"]);
                    assert_eq!(report["blockindex"], block["index"]);
                    assert_eq!(report["amount"], amount);
                    assert_eq!(report["events"][0]["amount"], amount);
                } else {
                    assert_eq!(report["result"], "mismatch");
                    assert_eq!(report["reason"], "fault");
                    assert!(report.get("events").is_none());
                }
                break;
            }
        }
        Ok(())
    }
}

#[tokio::test]
#[ignore = "private chain plus an independent exchange node, real relay and restart"]
async fn external_transfer_survives_gateway_restart() -> Result<()> {
    let mut net = Network::init(1)?;
    let destination = KeyPair::generate()?.get_script_hash();
    let (hash, raw) = transfer::fund(&net, destination, 12345)?;
    net.start().await?;
    net.ready(1, 0).await?;
    let api = Gateway::monitored(&net)?;
    let profile = api.profile();
    let mut first = api.command(&profile)?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    let control = {
        let control = super::agent::Agent::new(&net)?;
        control.configure_control(&mut first);
        control
    };
    let mut gateway = super::ChildNode(Some(first.spawn()?));
    let live = member::state(&net, "running", 1).await?;
    assert_eq!(live["role"], "exchange");
    assert_eq!(live["ready"], true);
    let unauthenticated = api.get("fees").send().await?;
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    let unauthenticated: Value = unauthenticated.json().await?;
    assert_eq!(unauthenticated["error"]["code"], -600);
    assert_eq!(unauthenticated.get("id"), Some(&Value::Null));
    let denied = api
        .rpc("getwalletbalance", json!([]))
        .basic_auth("custody", Some(api.password.as_str()))
        .send()
        .await?;
    assert_eq!(denied.status(), StatusCode::OK);
    let denied: Value = denied.json().await?;
    assert_eq!(denied["id"], 1);
    assert_eq!(denied["error"]["code"], -600, "{denied}");
    #[cfg(all(feature = "admin", feature = "mcp"))]
    let agent = api.agent.as_ref().context("exchange agent")?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agent_checks::catalog(&api, agent).await?;

    let preview = api
        .call(api.post("transactions/validate", json!({"tx":raw,"simulate":true})))
        .await
        .context("preflight before withdrawal relay")?;
    assert_eq!(preview["valid"], true, "{preview}");
    assert_eq!(preview["txid"], hash);
    assert_eq!(preview["simulation"]["vmstate"], "HALT");
    assert_eq!(preview["simulation"]["timed_out"], false);
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agent_checks::preflight(agent, &raw, &preview, true).await?;
    let disabled: Value = api
        .rpc("experimental_validaterawtransaction", json!([raw]))
        .basic_auth("custody", Some(api.password.as_str()))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(disabled["error"]["code"], -32601, "{disabled}");
    assert_eq!(
        api.call(api.rpc("getrawmempool", json!([]))).await?,
        json!([])
    );
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([]));
    let status = api
        .call(api.get(&format!("transactions/{hash}/status")))
        .await?;
    assert_eq!(status["status"], "not_found");
    #[cfg(all(feature = "admin", feature = "mcp"))]
    {
        let pending = agent
            .call("neo_get_transaction_status", json!({"tx_hash":hash}))
            .await?;
        assert_eq!(pending["status"], "not_found");
        assert_eq!(pending["tracked_for_rebroadcast"], false);
    }

    let relay = api
        .call(api.rpc("sendrawtransaction", json!([raw])))
        .await?;
    assert_eq!(relay["hash"], hash);
    transfer::verify(&net, &hash).await?;
    let tx = net.lookup(&hash).await?;
    let block = net
        .lookup(tx["data"]["blockhash"].as_str().context("block hash")?)
        .await?;
    let _fault = api.verify_rolled_back_credit(destination).await?;
    // Pause only the load balancer. Direct queries, reconciliation and
    // forwarding a committed receipt must still work during maintenance.
    #[cfg(all(feature = "admin", feature = "mcp"))]
    let pause = agent_checks::pause(&api, agent, &control).await?;
    api.reconcile(&destination.to_string(), &hash, &block["data"])
        .await?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    let mut saved_page = {
        let height = block["data"]["index"].as_u64().context("HALT height")?;
        let parent = block["data"]["previousblockhash"]
            .as_str()
            .context("HALT parent")?;
        let page =
            agent_checks::scan_page(agent, net.magic, destination, height, height, parent, true)?;
        if let Some(page) = page {
            assert_eq!(page["candidate_count"], 1);
            assert_eq!(page["candidates"][0]["txid"], hash);
            assert_eq!(page["candidates"][0]["amount"], "12345");
            assert_eq!(page["checkpoint"]["blockhash"], block["data"]["hash"]);
            let outbox = agent_checks::Outbox::capture(&api, agent, parent, &page).await?;
            Some((page, outbox))
        } else {
            None
        }
    };
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agent_checks::resume(&api, agent, &control, &pause).await?;
    gateway.shutdown()?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    if let Some((_, outbox)) = &saved_page {
        outbox.pending_offline()?;
    }
    // Simulate pointing at an empty primary volume while reusing both
    // populated plugin stores. A backup must never initialize that ledger
    // or reset their tip bindings. Reopen the original stores below.
    let dir = net.root.path().join("exchange");
    let wrong = member::command_at(&net, "exchange", None, &profile, 0)?
        .args(["--storage", "missing-ledger", "--backup-dir", "wrong-copy"])
        .stderr(std::process::Stdio::piped())
        .output()?;
    assert!(!wrong.status.success(), "backup created an absent ledger");
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("initialized ledger"));
    assert!(!dir.join("wrong-copy").exists());
    let backup = member::command_at(&net, "exchange", None, &profile, 0)?
        .args(["--backup-dir", "offline-copy"])
        .status()?;
    assert!(backup.success());
    assert!(dir.join("offline-copy/BACKUP_MANIFEST").is_file());
    let mut gateway = api.launch(&profile)?;
    api.reconcile(&destination.to_string(), &hash, &block["data"])
        .await?;
    let duplicate = api
        .call(api.post("transactions/validate", json!({"tx":raw,"simulate":false})))
        .await
        .context("duplicate preflight after gateway restart")?;
    assert_eq!(duplicate["already_confirmed"], true);
    assert_eq!(duplicate["valid"], false);
    #[cfg(all(feature = "admin", feature = "mcp"))]
    {
        agent_checks::preflight(agent, &raw, &duplicate, false).await?;
        let fault = agent
            .call("neo_get_transaction_status", json!({"tx_hash":_fault.0}))
            .await?;
        assert_eq!(fault["status"], "confirmed");
        assert_eq!(fault["blockindex"], _fault.1);
        assert_eq!(fault["vmstate"], "FAULT");
        assert_eq!(fault["execution_evidence"], "consistent");
        if let Some((page, outbox)) = &mut saved_page {
            let cursor = &page["checkpoint"];
            let first = cursor["height"].as_u64().context("saved height")? + 1;
            let last = fault["blockindex"].as_u64().context("FAULT height")?;
            let mut previous = cursor["blockhash"]
                .as_str()
                .context("saved hash")?
                .to_owned();
            // The older checkpoint cannot be used with the new start height.
            let stale = block["data"]["previousblockhash"]
                .as_str()
                .context("stale hash")?;
            agent_checks::scan_page(agent, net.magic, destination, first, first, stale, false)?;
            for from in (first..=last).step_by(64) {
                let to = last.min(from + 63);
                let resumed = agent_checks::scan_page(
                    agent,
                    net.magic,
                    destination,
                    from,
                    to,
                    &previous,
                    true,
                )?
                .context("missing resumed page")?;
                assert_eq!(resumed["candidates"], json!([]));
                assert_eq!(resumed["faulted_tx_count"], u64::from(to == last));
                outbox.resume(agent, to, &resumed)?;
                previous = resumed["checkpoint"]["blockhash"]
                    .as_str()
                    .context("resumed hash")?
                    .to_owned();
            }
            assert_eq!(previous, fault["blockhash"]);
        }
        agent_checks::batch(&api, agent, &hash, &fault).await?;
        agent
            .verify_transfer_range(&api, destination, &hash, &block["data"], &fault)
            .await?;
        agent.verify_receipts(net.magic, destination, &hash, &block["data"], &_fault.0)?;
    }
    gateway.shutdown()?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    if let Some((_, outbox)) = saved_page {
        outbox.ack_offline().await?;
    }
    net.owner.shutdown()
}

#[tokio::test]
#[ignore = "offline submission, gateway restart and validator reconnection"]
async fn pending_withdrawal_rebroadcasts_after_restart() -> Result<()> {
    let mut net = Network::init(1)?;
    let (hash, raw) = transfer::signed(&net)?;
    net.start().await?;
    let initial = net.ready(1, 0).await?;
    let api = Gateway::monitored(&net)?;
    let mut profile = api.profile();
    profile.push_str("\n[mempool]\nrebroadcast_interval_secs=2\n");
    let mut gateway = api.launch(&profile)?;
    member::state(&net, "running", 1).await?;
    let stopped = net
        .control(&initial["revision"], "stop_all", None, true, true)
        .await?;
    assert_eq!(stopped["running"], 0);
    for _ in 0..60 {
        if api.call(api.rpc("getconnectioncount", json!([]))).await? == 0 {
            break;
        }
        sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(api.call(api.rpc("getconnectioncount", json!([]))).await?, 0);
    let status = || api.call(api.get(&format!("transactions/{hash}/status")));
    let relay = api
        .call(api.rpc("sendrawtransaction", json!([raw])))
        .await?;
    assert_eq!(relay["hash"], hash);
    assert_eq!(status().await?["tracked_for_rebroadcast"], true);
    gateway.shutdown()?;
    let mut gateway = api.launch(&profile)?;
    let mut resumed = Value::Null;
    for _ in 0..120 {
        if let Ok(result) = status().await {
            resumed = result;
            if resumed["status"] == "mempool_verified" {
                break;
            }
        }
        sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(resumed["status"], "mempool_verified", "{resumed}");
    assert_eq!(resumed["tracked_for_rebroadcast"], true, "{resumed}");
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agent_checks::offline_withdrawal(
        api.agent.as_ref().context("exchange agent")?,
        &hash,
        &resumed,
    )
    .await?;
    // No new sendrawtransaction. The sole validator starts with an empty pool.
    net.control(&stopped["revision"], "start_all", None, false, true)
        .await?;
    net.ready(1, initial["height"].as_u64().context("height")?)
        .await?;
    transfer::verify(&net, &hash).await?;
    let confirmation = net.lookup(&hash).await?;
    let block = net
        .lookup(
            confirmation["data"]["blockhash"]
                .as_str()
                .context("block hash")?,
        )
        .await?;
    member::state(
        &net,
        "running",
        block["data"]["index"].as_u64().context("height")?,
    )
    .await?;
    // Reading a confirmed status via REST removes its registration. First
    // check that the gateway independently prunes it without a status lookup.
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agent_checks::wait_rebroadcast(api.agent.as_ref().context("exchange agent")?, |relay| {
        relay["tracked"] == 0
    })
    .await?;
    let confirmed = status().await?;
    assert_eq!(confirmed["status"], "confirmed");
    assert_eq!(confirmed["tracked_for_rebroadcast"], false);
    gateway.shutdown()?;
    net.owner.shutdown()
}
