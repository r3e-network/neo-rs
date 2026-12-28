//! Exercise signed NCSP through the production CLI, including external
//! StateRoot witnesses from a different node on the same private chain.
use super::{Gateway, Network, member, transfer};
use crate::{ChildNode, election, isolated_command};
use anyhow::{Context, Result, ensure};
use neo_cryptography::{Base64, Hex};
use neo_execution::{GasToken, NativeContract, Role};
use neo_primitives::UInt160;
use neo_protocol::{contract_scripts::get_bft_address, payloads::Transaction};
use neo_system::snapshot_history::SnapshotHistory;
use neo_wallets::KeyPair;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::time::{sleep, timeout};

#[path = "indexed/nft.rs"]
mod nft;
#[path = "indexed/stage.rs"]
mod stage;

struct Confirmed {
    hash: String,
    raw: String,
    height: u64,
}

async fn confirm(net: &Network, tx: &Transaction) -> Result<Confirmed> {
    let (hash, raw) = transfer::wire(tx)?;
    Ok(Confirmed {
        hash,
        raw,
        height: election::confirm(net, tx).await?,
    })
}

struct Transfers {
    payer: UInt160,
    recipient: UInt160,
    asset: UInt160,
    payment: Confirmed,
    reverted: Confirmed,
    minted: Confirmed,
    sent: Confirmed,
}

async fn rpc(api: &Gateway<'_>, method: &str, params: Value) -> Result<Value> {
    // Independent stores reuse one port across clean process restarts.
    api.call(api.rpc(method, params).header("Connection", "close"))
        .await
        .with_context(|| method.to_owned())
}

impl Transfers {
    async fn receipts(&self, api: &Gateway<'_>) -> Result<Value> {
        let mut logs = Vec::new();
        let gas = GasToken::new().hash();
        for (tx, asset) in [
            (&self.payment, gas),
            (&self.minted, self.asset),
            (&self.sent, self.asset),
        ] {
            let log = rpc(api, "getapplicationlog", json!([tx.hash])).await?;
            assert_eq!(log["txid"], tx.hash);
            let exec = &log["executions"][0];
            assert_eq!(exec["vmstate"], "HALT");
            ensure!(
                exec["notifications"]
                    .as_array()
                    .context("missing events")?
                    .iter()
                    .any(|e| e["eventname"] == "Transfer" && e["contract"] == asset.to_string())
            );
            logs.push(log);
        }
        let fault = rpc(api, "getapplicationlog", json!([self.reverted.hash])).await?;
        assert_eq!(fault["txid"], self.reverted.hash);
        assert_eq!(fault["executions"][0]["vmstate"], "FAULT");
        logs.push(fault);
        let owner = self.recipient.to_string();
        let nft = rpc(api, "getnep11balances", json!([owner])).await?;
        let token = &nft["balance"][0]["tokens"][0];
        assert_eq!(nft["balance"][0]["assethash"], self.asset.to_string());
        assert_eq!(token["tokenid"], Hex::encode(nft::ID));
        assert_eq!(token["amount"], "1");
        assert_eq!(token["lastupdatedblock"], self.sent.height);
        let former = self.payer.to_string();
        let old = rpc(api, "getnep11balances", json!([former])).await?;
        assert_eq!(old["balance"], json!([]));
        let balances = rpc(api, "getnep17balances", json!([owner])).await?;
        assert_eq!(balances["balance"][0]["assethash"], gas.to_string());
        assert_eq!(balances["balance"][0]["amount"], "12345");
        assert_eq!(
            balances["balance"][0]["lastupdatedblock"],
            self.payment.height
        );
        // Bound the comparison by the same committed block on both nodes.
        // A fast private chain can timestamp a transfer ahead of wall time.
        let end = rpc(api, "getblockheader", json!([self.sent.height, true])).await?["time"]
            .as_u64()
            .context("transfer block timestamp")?;
        let mut history = Vec::new();
        for (method, account, tx, asset, amount) in [
            ("getnep17transfers", &owner, &self.payment, gas, "12345"),
            ("getnep11transfers", &former, &self.minted, self.asset, "1"),
            ("getnep11transfers", &owner, &self.sent, self.asset, "1"),
        ] {
            let result = rpc(api, method, json!([account, 1, end])).await?;
            let row = &result["received"][0];
            assert_eq!(row["txhash"], tx.hash);
            assert_eq!(row["blockindex"], tx.height);
            assert_eq!(row["assethash"], asset.to_string());
            assert_eq!(row["amount"], amount);
            if asset == self.asset {
                assert_eq!(row["tokenid"], Hex::encode(nft::ID));
                if account == &former {
                    assert_eq!(result["sent"][0]["txhash"], self.sent.hash);
                }
            } else {
                // Checking the first row alone would miss a later rolled-back credit.
                assert_eq!(
                    result["received"].as_array().context("GAS receipts")?.len(),
                    1
                );
            }
            history.push(result);
        }
        Ok(json!([logs, nft, balances, history]))
    }

    async fn proofs(&self, api: &Gateway<'_>) -> Result<Value> {
        let contract = self.asset.to_string();
        let info = rpc(api, "getcontractstate", json!([contract])).await?;
        let id = i32::try_from(info["id"].as_i64().context("NFT contract id")?)?;
        let mut storage_key = vec![0x70];
        storage_key.extend(id.to_le_bytes());
        storage_key.extend(nft::ID);
        let reads = rpc(api, "getblockstatereads", json!([self.sent.height])).await?;
        assert_eq!(reads["block_index"], self.sent.height);
        let original = json!({
            "key": Base64::encode(storage_key),
            "value": Base64::encode(self.payer.to_bytes())
        });
        ensure!(
            reads["reads"]
                .as_array()
                .context("missing read set")?
                .contains(&original),
            "the transfer did not retain its first read of the NFT owner"
        );
        let mut roots = Vec::new();
        for (height, owner) in [
            (self.minted.height, self.payer),
            (self.sent.height, self.recipient),
        ] {
            let root = rpc(api, "getstateroot", json!([height])).await?;
            assert_eq!(root["index"], height);
            let hash = &root["roothash"];
            let params = json!([hash, contract, Base64::encode(nft::ID)]);
            let proof = rpc(api, "getproof", params.clone()).await?;
            let verified = rpc(api, "verifyproof", json!([hash, proof])).await?;
            assert_eq!(verified, Base64::encode(owner.to_bytes()));
            assert_eq!(rpc(api, "getstate", params).await?, verified);
            roots.push(hash.clone());
        }
        assert_ne!(roots[0], roots[1]);
        Ok(json!([reads, roots]))
    }
}

async fn maintenance(cmd: Command, action: &str) -> Result<Vec<u8>> {
    let mut command = tokio::process::Command::from(cmd);
    let child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let output = timeout(Duration::from_secs(90), child.wait_with_output())
        .await
        .with_context(|| format!("timed out during {action}"))??;
    ensure!(
        output.status.success(),
        "{action} failed with {}",
        output.status
    );
    Ok(output.stdout)
}

async fn reject_pin(mut cmd: Command, expected: &str) -> Result<()> {
    cmd.args([
        "--trust-ncsp-indexes",
        "--ncsp-package-sha256",
        &"ab".repeat(32),
    ]);
    reject(cmd, expected).await
}

async fn reject(cmd: Command, expected: &str) -> Result<()> {
    let output = timeout(
        Duration::from_secs(45),
        tokio::process::Command::from(cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .with_context(|| format!("timed out waiting for {expected}"))??;
    ensure!(
        !output.status.success(),
        "unexpected success instead of {expected}"
    );
    ensure!(
        [&output.stderr, &output.stdout]
            .iter()
            .any(|bytes| String::from_utf8_lossy(bytes).contains(expected)),
        "unexpected failure instead of {expected}"
    );
    Ok(())
}

fn set_reference(cmd: &mut Command, net: &Network, public: &str) {
    cmd.env("NEO_NCSP_ML_DSA_PUBKEY", public.trim())
        .env(
            "NEO_NCSP_STATE_ROOT_RPC",
            format!("http://127.0.0.1:{}/", net.base + 11),
        )
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1");
}

// The chain continues while the source shuts down. Wait for a witness at
// the exported height itself, even if later roots are already signed.
async fn signed_anchor(net: &Network, package: &Path) -> Result<SnapshotHistory> {
    let mut file = File::open(package)?;
    let mut header = [0; 44];
    file.read_exact(&mut header)?;
    ensure!(&header[..5] == b"NCSP\x04", "expected an indexed NCSP v4");
    let len = u32::from_le_bytes(header[8..12].try_into()?);
    ensure!((1..=16 * 1024).contains(&len));
    let mut manifest = vec![0; len as usize];
    file.read_exact(&mut manifest)?;
    let mut manifest: Value = serde_json::from_slice(&manifest)?;
    let history: SnapshotHistory = serde_json::from_value(manifest["history"].take())?;
    let h = history.height;
    ensure!(
        history.network == net.magic && history.full_state && history.compact_through.is_none()
    );
    assert_eq!(
        net.rpc(1, "getblockhash", json!([h])).await?,
        history.block_hash
    );
    timeout(Duration::from_secs(45), async {
        loop {
            let root = net.rpc(1, "getstateroot", json!([h])).await?;
            assert_eq!(root["index"], h);
            assert_eq!(root["roothash"], history.state_root);
            if let Some(witness) = root["witnesses"].get(0) {
                let invocation = witness["invocation"]
                    .as_str()
                    .context("missing state vote")?;
                ensure!(Base64::decode(invocation)?.len() == 66);
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .with_context(|| format!("state validator did not sign exported height {h}"))??;
    Ok(history)
}

async fn offline_start(
    api: &Gateway<'_>,
    role: &str,
    mut command: Command,
    tip: &SnapshotHistory,
) -> Result<ChildNode> {
    let mut node = ChildNode(Some(command.spawn()?));
    // member::state_at intentionally requires peers. The network is stopped
    // here to rule out filling any missing rows by replaying from a peer.
    timeout(Duration::from_secs(60), async {
        loop {
            ensure!(
                node.0
                    .as_mut()
                    .context("missing child")?
                    .try_wait()?
                    .is_none(),
                "{role} stopped"
            );
            match api
                .rpc("getblockcount", json!([]))
                .header("Connection", "close")
                .basic_auth("custody", Some(api.password.as_str()))
                .send()
                .await
            {
                Err(e) if e.is_connect() => sleep(Duration::from_millis(200)).await,
                reply => {
                    let count: Value = reply?.error_for_status()?.json().await?;
                    assert_eq!(count["result"], u64::from(tip.height) + 1);
                    return Ok::<_, anyhow::Error>(());
                }
            }
        }
    })
    .await
    .context("restored RPC did not start")??;
    assert_eq!(
        rpc(api, "getblockhash", json!([tip.height])).await?,
        tip.block_hash
    );
    let root = rpc(api, "getstateroot", json!([tip.height])).await?;
    assert_eq!(root["roothash"], tip.state_root);
    ensure!(
        root["witnesses"].get(0).is_some(),
        "restored tip lost its signed root"
    );
    Ok(node)
}

#[cfg(all(feature = "admin", feature = "mcp"))]
async fn check_policy_receipt(
    agent: &crate::agent::Agent,
    history: &SnapshotHistory,
    report: &Value,
) -> Result<()> {
    // RPC can become available before the Agent starts accepting requests.
    let status = timeout(Duration::from_secs(30), async {
        loop {
            match agent.call("neo_get_node_status", json!({})).await {
                Err(err)
                    if err
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(|e| e.is_connect() || e.is_timeout()) =>
                {
                    sleep(Duration::from_millis(200)).await;
                }
                result => return result,
            }
        }
    })
    .await
    .context("waiting for the restored archive Agent")??;
    assert_eq!(status["network_magic"], history.network);
    assert_eq!(status["current_height"], history.height);
    assert_eq!(status["tip_hash"], history.block_hash);
    check_policy_history(&status["snapshot_history"], history, report);
    Ok(())
}

fn check_policy_history(installed: &Value, history: &SnapshotHistory, report: &Value) {
    assert_eq!(installed["height"], history.height);
    assert_eq!(installed["block_hash"], history.block_hash);
    assert_eq!(installed["state_root"], history.state_root);
    let source = &installed["source"];
    for key in ["package_sha256", "operator_key_sha256", "snapshot_id"] {
        assert_eq!(source[key], report[key]);
    }
    assert_eq!(
        source["assurance"],
        json!({
            "root_authority": "state_validator",
            "state_validator_witness": true,
            "rpc_origins": 1,
            "matched_indexes": ["application_logs", "state_reads"],
            "proof": null,
        })
    );
}

#[tokio::test]
#[ignore = "signed private archive, full-state and pruned NCSP restores with no backfill peers"]
async fn signed_archive_snapshot_restores_history_and_proofs() -> Result<()> {
    let mut net = Network::init(1)?;
    net.start().await?;
    net.ready(1, 0).await?;
    let mut producer = std::mem::take(&mut net.owner);
    let api = Gateway::new(&net);
    let exchange = api.profile();
    let mut archive = exchange.clone();
    archive.push_str("\n[state_reads]\nenabled=true\npersist=true\nmax_cached_blocks=1\n");
    let mut source = member::launch(&net, "archive", None, &archive)?;
    member::state(&net, "running", 1).await?;
    let identity = KeyPair::generate()?;
    let cfg = election::signing_role(&net, &identity, "state_root", 1);
    let mut voter = member::launch_at(&net, "state-validator", Some(&identity), &cfg, 1)?;
    member::state_at(&net, "waiting_for_designation", 1, 1).await?;
    let assigned = election::designate(&net, Role::StateValidator, &identity, 30).await?;
    member::state_at(&net, "running", assigned + 1, 1).await?;
    let txs = nft::issue(&net).await?;
    member::state(&net, "running", txs.sent.height + 1).await?;
    let receipts = txs.receipts(&api).await?;
    let proofs = txs.proofs(&api).await?;
    source.shutdown()?;

    let package = net.root.path().join("archive.ncsp");
    let mut export = member::command_at(&net, "archive", None, &archive, 0)?;
    export
        .arg("--export-ncsp")
        .arg(&package)
        .arg("--export-ncsp-indexes");
    maintenance(export, "indexed export").await?;
    let history = signed_anchor(&net, &package).await?;
    ensure!(u64::from(history.height) > txs.sent.height);
    let signing = |args: &[&str]| {
        let mut cmd = isolated_command();
        cmd.current_dir(net.root.path()).arg("ncsp").args(args);
        cmd
    };
    maintenance(
        signing(&["keygen", "--out", "signing.key"]),
        "operator key generation",
    )
    .await?;
    maintenance(
        signing(&["sign", "--key", "signing.key", "--package", "archive.ncsp"]),
        "operator signature",
    )
    .await?;
    let public = String::from_utf8(
        maintenance(
            signing(&["pubkey", "--key", "signing.key"]),
            "operator public key",
        )
        .await?,
    )?;
    let inspect = signing(&[
        "inspect",
        "--package",
        "archive.ncsp",
        "--pubkey",
        public.trim(),
        "--state-input",
        "state.ncsi",
    ]);
    let report: Value =
        serde_json::from_slice(&maintenance(inspect, "signed state inspection").await?)?;
    assert_eq!(report["schema"], "neo-rs.ncsp.inspect.v1");
    assert_eq!(report["checks"]["proof_verified"], false);
    assert_eq!(report["checks"]["state_root_verified"], false);
    assert_eq!(report["history"]["state_root"], history.state_root);
    assert_eq!(report["history"]["block_hash"], history.block_hash);
    let pin = report["package_sha256"]
        .as_str()
        .context("missing NCSP file digest")?;
    assert_eq!(pin.len(), 64);
    let genesis = net.rpc(1, "getblockhash", json!([0])).await?;
    assert_eq!(report["genesis"], genesis);
    let journal = Hex::try_decode(
        report["contract_state"]["journal"]
            .as_str()
            .context("missing SP1 state journal")?,
    )?;
    assert_eq!(journal.len(), 152);
    let input = std::fs::read(net.root.path().join("state.ncsi"))?;
    assert_eq!(&input[..4], b"NCSI");
    assert_eq!(&input[4..120], &journal[4..120]);
    // Optional cross-workspace proving fixture. The normal role matrix
    // creates nothing outside its TempDir. Never copy a wallet or secret.
    if let Some(dir) = std::env::var_os("NEO_TEST_NCSP_FIXTURE") {
        let dir = Path::new(&dir);
        std::fs::create_dir(dir)?;
        for name in ["archive.ncsp", "archive.ncsp.sig", "state.ncsi"] {
            std::fs::copy(net.root.path().join(name), dir.join(name))?;
        }
        std::fs::write(dir.join("inspect.json"), serde_json::to_vec(&report)?)?;
        std::fs::write(dir.join("operator.pub"), public.trim())?;
        let reference = json!({
            "genesis":genesis,"network":net.magic,
            "block_hash":net.rpc(1,"getblockhash",json!([history.height])).await?,
            "root":net.rpc(1,"getstateroot",json!([history.height])).await?,
        });
        std::fs::write(dir.join("anchor.json"), serde_json::to_vec(&reference)?)?;
    }
    let receiver = |role: &str, profile: &str, slot: u16| -> Result<Command> {
        let mut import = member::command_at(&net, role, None, profile, slot)?;
        import
            .arg("--import-ncsp")
            .arg(&package)
            .arg("--import-only");
        set_reference(&mut import, &net, &public);
        Ok(import)
    };
    // The separate archive uses CLI pins only. The independent node above
    // supplied the genesis, block hash and signed checkpoint. Match two of
    // our own export's indexes so the receipt distinguishes restored from pinned.
    let policy_path = net.root.path().join("state-validator-policy.json");
    let policy = json!({
        "schema": "neo-rs.ncsp.policy.v1",
        "root_authority": "state_validator",
        "network": net.magic,
        "genesis": genesis,
        "height": history.height,
        "block_hash": history.block_hash,
        "state_root": history.state_root,
        "package_sha256": pin,
        "operator_key_sha256": report["operator_key_sha256"],
        "expected_indexes": {
            "application_logs": report["sections"][1]["sha256"],
            "state_reads": report["sections"][3]["sha256"],
        },
    });
    std::fs::write(&policy_path, serde_json::to_vec(&policy)?)?;
    let mut policy_import = receiver("archive", &archive, 3)?;
    let mut policy_reopen = member::command_at(&net, "archive", None, &archive, 3)?;
    for cmd in [&mut policy_import, &mut policy_reopen] {
        cmd.arg("--ncsp-policy").arg(&policy_path).args([
            "--trusted-state-root",
            &format!("{}:{}", history.height, history.state_root),
            "--ncsp-package-sha256",
            pin,
            "--trust-ncsp-indexes",
        ]);
    }
    // A receiver may split its pins between a profile and CLI. The same
    // pair must be accepted by inspection and a real --check-config.
    let path = policy_import.get_current_dir().context("policy receiver")?;
    let mut cfg: toml::Value = toml::from_str(&std::fs::read_to_string(path.join("node.toml"))?)?;
    let sync = cfg["fast_sync"].as_table_mut().context("sync profile")?;
    sync.insert("trust_indexes".into(), true.into());
    sync.insert(
        "ncsp_policy".into(),
        policy_path.to_str().context("policy path")?.into(),
    );
    let check_path = path.join("policy-profile.toml");
    std::fs::write(&check_path, toml::to_string(&cfg)?)?;
    let root = format!("{}:{}", history.height, history.state_root);
    let mut check = signing(&[
        "inspect",
        "--package",
        "archive.ncsp",
        "--pubkey",
        public.trim(),
        "--role",
        "archive",
        "--trusted-state-root",
        &root,
        "--expect-sha256",
        pin,
    ]);
    check.arg("--config").arg(&check_path);
    let report_cfg: Value = serde_json::from_slice(&maintenance(check, "policy check").await?)?;
    let receiver_policy = &report_cfg["target"];
    assert_eq!(receiver_policy["root_authority"], "state_validator");
    assert_eq!(receiver_policy["proof_required"], false);
    assert_eq!(receiver_policy["state_root_pin_checked"], true);
    assert_eq!(receiver_policy["package_pin_checked"], true);
    let mut check = isolated_command();
    check
        .current_dir(path)
        .arg("--config")
        .arg(&check_path)
        .args([
            "--role",
            "archive",
            "--trusted-state-root",
            &root,
            "--ncsp-package-sha256",
            pin,
            "--check-config",
        ]);
    maintenance(check, "policy profile plus CLI").await?;
    // Profile settings remain in effect on both offline restarts. The exchange
    // uses the equivalent one-off CLI pin, checked before import and on reopen.
    archive.insert_str(0, &format!("trust_indexes=true\npackage_sha256='{pin}'\n"));
    for (role, profile, slot) in [("archive", &archive, 2), ("exchange", &exchange, 0)] {
        let mut import = receiver(role, profile, slot)?;
        // Ask the package reader about the very profile the receiver will
        // use, before opening a second database or asking the external RPC.
        let dir = import.get_current_dir().context("receiver directory")?;
        let mut preflight = signing(&[
            "inspect",
            "--package",
            "archive.ncsp",
            "--pubkey",
            public.trim(),
            "--expect-id",
            report["snapshot_id"].as_str().unwrap(),
            "--role",
            role,
            "--trusted-state-root",
            &format!("{}:{}", history.height, history.state_root),
        ]);
        for (i, name) in ["state_reads", "tokens_tracker", "application_logs"]
            .iter()
            .enumerate()
        {
            let sha = report["sections"][3 - i]["sha256"]
                .as_str()
                .context("missing section SHA-256")?;
            preflight.args(["--expect-index", &format!("{name}={sha}")]);
        }
        preflight.arg("--config").arg(dir.join("node.toml"));
        let raw = maintenance(preflight, "offline recipient check").await?;
        ensure!(!String::from_utf8_lossy(&raw).contains(api.password.as_str()));
        let inspected: Value = serde_json::from_slice(&raw)?;
        let target = &inspected["target"];
        assert_eq!(target["role"], role);
        assert_eq!(target["package_compatible"], true);
        assert_eq!(target["network"], net.magic);
        assert_eq!(target["state_root_pin_checked"], true);
        assert_eq!(target["package_pin_checked"], role == "archive");
        assert_eq!(target["requirements"]["full_state"], role == "archive");
        assert_eq!(
            target["requirements"]["state_reads"].is_object(),
            role == "archive"
        );
        assert_eq!(target["requirements"]["tokens_tracker"]["nep17"], true);
        assert_eq!(inspected["history"], report["history"]);
        assert_eq!(inspected["checks"]["proof_verified"], false);
        assert_eq!(
            inspected["checks"]["indexes_matched"],
            json!(["application_logs", "tokens_tracker", "state_reads"])
        );
        assert_eq!(inspected["snapshot_id"], report["snapshot_id"]);
        if role == "exchange" {
            // A standalone profile can name a path without selecting a persistent
            // engine. Test it without role defaults, with and without a CLI override.
            let check_path = dir.join("standalone.toml");
            let mut cfg: toml::Value =
                toml::from_str(&std::fs::read_to_string(dir.join("node.toml"))?)?;
            cfg.as_table_mut().unwrap().remove("role");
            for (file, flag, expected) in [
                (None, None, true),
                (Some(""), None, true),
                (Some("mdbx"), Some("MeMoRy"), true),
                (Some("memory"), Some("hybrid"), false),
                (None, Some("mdbx"), false),
            ] {
                let storage = cfg["storage"].as_table_mut().unwrap();
                storage.remove("backend");
                if let Some(value) = file {
                    storage.insert("backend".into(), value.into());
                }
                std::fs::write(&check_path, toml::to_string(&cfg)?)?;
                let mut standalone = signing(&[
                    "inspect",
                    "--package",
                    "archive.ncsp",
                    "--pubkey",
                    public.trim(),
                ]);
                standalone.arg("--config").arg(&check_path);
                if let Some(value) = flag {
                    standalone.args(["--backend", value]);
                }
                let checked: Value =
                    serde_json::from_slice(&maintenance(standalone, "standalone receiver").await?)?;
                assert_eq!(
                    checked["target"]["in_memory"], expected,
                    "file={file:?} flag={flag:?}"
                );
            }
        }
        if role == "exchange" {
            // A failed first import must leave the same target usable.
            let mut mismatch = member::command_at(&net, role, None, profile, slot)?;
            mismatch
                .arg("--import-ncsp")
                .arg(&package)
                .arg("--import-only")
                .env("NEO_NCSP_ML_DSA_PUBKEY", public.trim());
            reject_pin(mismatch, "package SHA-256 does not match").await?;
            import.args(["--trust-ncsp-indexes", "--ncsp-package-sha256", pin]);
        }
        maintenance(import, role).await?;
    }
    maintenance(policy_import, "archive with StateValidator policy").await?;
    stage::consensus(&net, &package, &policy_path, &history, &report, &public).await?;
    voter.shutdown()?;
    producer.shutdown()?;

    for _ in 0..2 {
        let cmd = member::command_at(&net, "archive", None, &archive, 2)?;
        let mut restored = offline_start(&api, "archive", cmd, &history).await?;
        assert_eq!(txs.receipts(&api).await?, receipts);
        assert_eq!(txs.proofs(&api).await?, proofs);
        restored.shutdown()?;
    }
    // Reopen with no operator key, signing node or reference RPC available.
    #[cfg(all(feature = "admin", feature = "mcp"))]
    let agent = crate::agent::Agent::new(&net)?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agent.configure(&mut policy_reopen);
    let mut checked = offline_start(&api, "archive", policy_reopen, &history).await?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    check_policy_receipt(&agent, &history, &report).await?;
    assert_eq!(txs.receipts(&api).await?, receipts);
    assert_eq!(txs.proofs(&api).await?, proofs);
    checked.shutdown()?;
    reject_pin(
        member::command_at(&net, "exchange", None, &exchange, 0)?,
        "installed indexed NCSP package SHA-256",
    )
    .await?;
    let cmd = member::command_at(&net, "exchange", None, &exchange, 0)?;
    let mut gateway = offline_start(&api, "exchange", cmd, &history).await?;
    assert_eq!(txs.receipts(&api).await?, receipts);
    // Pruning old MPT nodes must not turn a full archive's ledger into
    // compact history. Check the actual signed bytes independently.
    for (tx, state) in [
        (&txs.payment, "HALT"),
        (&txs.reverted, "FAULT"),
        (&txs.minted, "HALT"),
        (&txs.sent, "HALT"),
    ] {
        let status = api
            .call(api.get(&format!("transactions/{}/status", tx.hash)))
            .await?;
        assert_eq!(status["status"], "confirmed");
        assert_eq!(status["txid"], tx.hash);
        assert_eq!(status["blockindex"], tx.height);
        assert_eq!(status["vmstate"], state);
        assert_eq!(status["transaction_available"], true);
        assert_eq!(status["compact_history"], false);
        assert_eq!(
            status.get("witnesses_may_be_incomplete"),
            Some(&Value::Null)
        );
        let raw = rpc(&api, "getrawtransaction", json!([tx.hash, false])).await?;
        ensure!(
            raw == tx.raw,
            "signed transaction changed at height {}",
            tx.height
        );
    }
    let scan = api
        .call(api.get(&format!(
            "blocks/{}/transfers?address={}",
            txs.reverted.height, txs.recipient
        )))
        .await?;
    assert_eq!(scan["faulted_tx_count"], 1);
    assert_eq!(scan["nep17_transfers"], json!([]));
    gateway.shutdown()
}
