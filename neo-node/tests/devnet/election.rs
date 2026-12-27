//! Exercise a real committee refresh with one seat and two independent
//! processes. The original validator is the test devnet's only genesis key.
use super::{
    Network,
    member::{launch, launch_at, state, state_at},
    transfer,
};
use anyhow::{Context, Result, bail, ensure};
use neo_cryptography::{Base64, ECPoint, Hex};
use neo_execution::{NativeContract, NeoToken, Role, role_management::RoleManagement};
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::{
    ProtocolSettings,
    contract_scripts::{Contract, get_bft_address},
    payloads::{Signer, Transaction, Witness},
};
use neo_vm::{OpCode, ScriptBuilder};
use neo_wallets::KeyPair;
use serde_json::json;
use std::time::Duration;
use tokio::time::sleep;

#[path = "committee.rs"]
mod committee;

fn neo_call(script: &mut ScriptBuilder, method: &[u8], count: i64, check: bool) -> Result<()> {
    script.emit_push_int(count);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(15);
    script.emit_push(method);
    script.emit_push(&NeoToken::new().hash().to_bytes());
    script
        .emit_syscall("System.Contract.Call")
        .map_err(|_| anyhow::anyhow!("NEO call"))?;
    if check {
        script.emit_opcode(OpCode::ASSERT);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Ballot {
    RegisterAndVote = 1,
    Withdraw,
    VoteAgain,
}

async fn vote(net: &Network, payer: UInt160, candidate: &KeyPair, ballot: Ballot) -> Result<u64> {
    let mut script = ScriptBuilder::new();
    let mut signers = vec![Signer::new(payer, WitnessScope::CALLED_BY_ENTRY)];
    if matches!(ballot, Ballot::RegisterAndVote) {
        // The single genesis multisig is also the committee. Lower the
        // registration fee on this disposable chain via its native contract
        // to stay under the ordinary block proposal fee budget.
        script.emit_push_int(100_000_000);
        neo_call(&mut script, b"setRegisterPrice", 1, false)?;
        script.emit_push(&candidate.compressed_public_key());
        neo_call(&mut script, b"registerCandidate", 1, true)?;
        signers.push(Signer::new(
            candidate.get_script_hash(),
            WitnessScope::CALLED_BY_ENTRY,
        ));
    }
    if matches!(ballot, Ballot::Withdraw) {
        script.emit_opcode(OpCode::PUSHNULL);
    } else {
        script.emit_push(&candidate.compressed_public_key());
    }
    script.emit_push(&payer.to_bytes());
    neo_call(&mut script, b"vote", 2, true)?;
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(signers);
    tx.set_valid_until_block(256);
    tx.set_system_fee(300_000_000);
    tx.set_network_fee(30_000_000);
    tx.set_nonce(ballot as u32);
    transfer::sign_payer(net, &mut tx)?;
    if matches!(ballot, Ballot::RegisterAndVote) {
        let mut invoke = ScriptBuilder::new();
        invoke.emit_push(&candidate.sign(&neo_protocol::get_sign_data_vec(&tx, net.magic)?)?);
        let verification = Contract::create_signature_contract(candidate.get_public_key_point()?);
        tx.add_witness(Witness::new_with_scripts(
            invoke.to_array(),
            verification.script,
        ));
    }
    confirm(net, &tx).await
}

pub(super) async fn confirm(net: &Network, tx: &Transaction) -> Result<u64> {
    let (hash, raw) = transfer::wire(tx)?;
    net.rpc(1, "sendrawtransaction", json!([raw])).await?;
    for _ in 0..80 {
        let detail = net.lookup(&hash).await?;
        if let Some(blockhash) = detail["data"]["blockhash"].as_str() {
            let log = net.confirmed_log(1, &hash).await?;
            ensure!(
                log["executions"][0]["vmstate"] == "HALT",
                "governance failed: {}",
                log["executions"][0]["exception"]
            );
            let block = net.lookup(blockhash).await?;
            return block["data"]["index"].as_u64().context("vote height");
        }
        sleep(Duration::from_millis(500)).await;
    }
    bail!("governance transaction was not confirmed")
}

async fn handover(net: &Network, voted: u64, outgoing: &ECPoint, incoming: &ECPoint) -> Result<()> {
    let expected =
        |key: &ECPoint| Contract::create_multi_sig_contract(1, std::slice::from_ref(key));
    let outgoing = expected(outgoing);
    let incoming = expected(incoming);
    for offset in 0..=2 {
        let block = net
            .rpc(1, "getblock", json!([voted + offset, true]))
            .await?;
        let signing = if offset == 2 { &incoming } else { &outgoing };
        let next = if offset == 0 { &outgoing } else { &incoming };
        assert_eq!(
            block["witnesses"][0]["verification"],
            Base64::encode(&signing.script)
        );
        assert_eq!(
            block["nextconsensus"],
            next.script_hash()
                .to_address_with_version(ProtocolSettings::default_settings().address_version)
        );
    }
    eprintln!("verified voting block {voted} and both handover blocks");
    Ok(())
}

#[cfg(all(feature = "admin", feature = "mcp"))]
async fn candidate_agent(
    net: &Network,
    agent: &super::agent::Agent,
    expected: &serde_json::Value,
    next_validator: &ECPoint,
) -> Result<()> {
    // The ledger, health sampler and dBFT actor can cross a block boundary
    // between reads. Compare a complete report from this term, never votes
    // from different observations or an expected view number.
    let minimum = expected["observed_height"]
        .as_u64()
        .context("role height")?;
    let signing = expected["state"] == "validating";
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let report = agent.call("neo_get_consensus_status", json!({})).await?;
        let live = &report["role_status"];
        let round = &report["consensus"];
        if report["sample_status"] == "fresh"
            && live["state"] == expected["state"]
            && live["observed_height"]
                .as_u64()
                .is_some_and(|h| h >= minimum)
            && report["dbft_state"] == expected["state"]
            && (!signing || round.is_object())
        {
            let height = report["current_height"].as_u64().context("MCP tip")?;
            assert_eq!(report["network_magic"], net.magic);
            assert_eq!(report["block_count"], height + 1);
            assert_eq!(live["observed_height"], height);
            assert_eq!(live["role"], "candidate");
            for field in [
                "ready",
                "registered",
                "votes",
                "committee",
                "committee_count",
                "validator_for_next_block",
                "validator_count",
                "dbft_running",
            ] {
                assert_eq!(live.get(field), expected.get(field), "candidate {field}");
            }
            if signing {
                assert_eq!(live["signing_height"], height + 1);
                assert_eq!(round["height"], height + 1);
                assert_eq!(round["primary"], 0);
                assert_eq!(round["seat"], 0);
                assert_eq!(round["quorum"], 1);
                assert_eq!(round["observed_seats"], 1);
                assert!(round["sample_age_ms"].as_u64().is_some_and(|ms| ms <= 5000));
                for field in ["view", "preparations", "commits", "height_commits"] {
                    ensure!(round[field].is_u64(), "missing round {field}");
                }
            } else {
                assert_eq!(live.get("signing_height"), Some(&serde_json::Value::Null));
                assert_eq!(report.get("consensus"), Some(&serde_json::Value::Null));
            }
            // The tip may advance between these calls, but the next ballot
            // is submitted only after checking the current term.
            let set = agent.call("neo_get_validator_set", json!({})).await?;
            let tip = set["current_height"]
                .as_u64()
                .context("validator set tip")?;
            ensure!(tip >= height, "validator set predates the role observation");
            if tip == height {
                assert_eq!(set["tip_hash"], report["tip_hash"]);
            }
            assert_eq!(set["network_magic"], net.magic);
            assert_eq!(set["signing_height"], tip + 1);
            assert_eq!(set["validator_count"], 1);
            assert_eq!(set["quorum"], 1);
            assert_eq!(set["view0_primary"], 0);
            assert_eq!(
                set["validators"],
                json!([{"index":0, "public_key":Hex::encode(next_validator.as_bytes())}])
            );
            return Ok(());
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "MCP did not report {} at or after {minimum}, last height {}, reason {}",
            expected["state"],
            report["current_height"],
            report["reason"]
        );
        sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
#[ignore = "two processes and real governance transactions on an isolated private chain"]
async fn elected_candidate_joins_and_leaves_without_restarting() -> Result<()> {
    let mut net = Network::init(1)?;
    let incumbent = transfer::committee(&net)?.remove(0).0;
    let candidate = KeyPair::generate()?;
    let challenger = candidate.get_public_key_point()?;
    let payer = get_bft_address(std::slice::from_ref(&incumbent));
    net.start().await?;
    net.ready(1, 0).await?;
    let mut cmd = super::member::command_at(
        &net,
        "candidate",
        Some(&candidate),
        r#"
[rpc]
enabled=false
[dbft]
enabled=true
auto_start=true
min_sync_peers=1
"#,
        0,
    )?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    let agent = {
        let agent = super::agent::Agent::new(&net)?;
        agent.configure(&mut cmd);
        // This port is already used by health. It must remain inert without --web.
        cmd.arg("--admin-port").arg((net.base + 33).to_string());
        agent
    };
    let mut standby = super::ChildNode(Some(cmd.spawn()?));
    let initial = state(&net, "standby", 1).await?;
    assert_eq!(initial["registered"], false);
    assert!(initial["signing_height"].is_null());
    #[cfg(all(feature = "admin", feature = "mcp"))]
    {
        let health: serde_json::Value = net
            .client
            .get(format!("http://127.0.0.1:{}/healthz", net.base + 33))
            .timeout(Duration::from_secs(3))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(health["rpc_enabled"], false);
        let config = agent.call("neo_get_runtime_config", json!({})).await?;
        assert_eq!(config["network_magic"], net.magic);
        assert_eq!(config["role"], "candidate");
        assert_eq!(config["consensus_configured"], true);
        for listener in ["rpc", "web", "explorer"] {
            assert_eq!(config[listener], false, "unexpected {listener} listener");
        }
        let catalog = agent.list().await?;
        let tools = catalog["tools"].as_array().context("MCP tools")?;
        for name in [
            "neo_get_node_status",
            "neo_get_consensus_status",
            "neo_get_validator_set",
            "neo_get_sync_status",
            "neo_get_block_count",
        ] {
            ensure!(
                tools
                    .iter()
                    .any(|t| t["name"] == name && t["annotations"]["readOnlyHint"] == true),
                "missing read-only tool {name}"
            );
        }
        candidate_agent(&net, &agent, &initial, &incumbent).await?;
    }
    let voted = vote(&net, payer, &candidate, Ballot::RegisterAndVote).await?;
    let elected = state(&net, "validating", voted + 3).await?;
    assert_eq!(elected["votes"], "100000000");
    assert_eq!(elected["validator_for_next_block"], true);
    assert_eq!(
        elected["signing_height"].as_u64(),
        elected["observed_height"].as_u64().map(|h| h + 1)
    );
    #[cfg(all(feature = "admin", feature = "mcp"))]
    candidate_agent(&net, &agent, &elected, &challenger).await?;
    handover(&net, voted, &incumbent, &challenger).await?;
    let withdrawn = vote(&net, payer, &candidate, Ballot::Withdraw).await?;
    let retired = state(&net, "standby", withdrawn + 3).await?;
    assert_eq!(retired["registered"], true);
    assert_eq!(retired["votes"], "0");
    assert_eq!(retired["validator_for_next_block"], false);
    assert!(retired["signing_height"].is_null());
    #[cfg(all(feature = "admin", feature = "mcp"))]
    candidate_agent(&net, &agent, &retired, &incumbent).await?;
    handover(&net, withdrawn, &challenger, &incumbent).await?;
    // The same process must take another term with the registered identity.
    // Voting again needs neither re-registration nor a candidate witness.
    let returned = vote(&net, payer, &candidate, Ballot::VoteAgain).await?;
    let reelected = state(&net, "validating", returned + 3).await?;
    assert_eq!(reelected["registered"], true);
    assert_eq!(reelected["votes"], elected["votes"]);
    assert_eq!(reelected["validator_for_next_block"], true);
    assert_eq!(
        reelected["signing_height"].as_u64(),
        reelected["observed_height"].as_u64().map(|h| h + 1)
    );
    #[cfg(all(feature = "admin", feature = "mcp"))]
    candidate_agent(&net, &agent, &reelected, &challenger).await?;
    handover(&net, returned, &incumbent, &challenger).await?;
    standby.shutdown()?;
    net.owner.shutdown()
}

pub(super) fn signing_role(net: &Network, identity: &KeyPair, purpose: &str, slot: u16) -> String {
    format!(
        r#"
[rpc]
enabled=true
bind_address="127.0.0.1"
port={}
[signer_service]
enabled=true
state_path="signer.json"
quota_limit_units=1000
[[signer_service.providers]]
id="local"
type="nep6"
enabled=true
default=true
security_level="software"
purposes=["{purpose}"]
canonical_encodings=["neo-n3-sign-data-v1"]
algorithms=["ecdsa-p256-sha256"]
[[signer_service.providers.keys]]
key_id="service"
version=1
account="{}"
public_key_hex="{}"
purposes=["{purpose}"]
"#,
        net.base + 34 + 3 * slot,
        identity.get_script_hash(),
        Hex::encode(identity.compressed_public_key())
    )
}

pub(super) async fn designate(net: &Network, role: Role, key: &KeyPair, nonce: u32) -> Result<u64> {
    designate_keys(net, role, std::slice::from_ref(key), nonce).await
}

pub(super) async fn designate_keys(
    net: &Network,
    role: Role,
    keys: &[KeyPair],
    nonce: u32,
) -> Result<u64> {
    let payer = get_bft_address(&[transfer::committee(net)?.remove(0).0]);
    let mut script = ScriptBuilder::new();
    for key in keys.iter().rev() {
        script.emit_push(&key.compressed_public_key());
    }
    script.emit_push_int(i64::try_from(keys.len())?);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(i64::from(role as u8));
    script.emit_push_int(2);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(15);
    script.emit_push(b"designateAsRole");
    script.emit_push(&RoleManagement::new().hash().to_bytes());
    script
        .emit_syscall("System.Contract.Call")
        .map_err(|_| anyhow::anyhow!("role call"))?;
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(vec![Signer::new(payer, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_valid_until_block(256);
    tx.set_system_fee(100_000_000);
    tx.set_network_fee(30_000_000);
    tx.set_nonce(nonce);
    transfer::sign_payer(net, &mut tx)?;
    let height = confirm(net, &tx).await?;
    eprintln!("role designation at height {height}");
    Ok(height)
}

#[tokio::test]
#[ignore = "two local processes and real committee designations"]
async fn oracle_follows_designation_changes() -> Result<()> {
    let mut net = Network::init(1)?;
    let identity = KeyPair::generate()?;
    let other = KeyPair::generate()?;
    net.start().await?;
    net.ready(1, 0).await?;
    let cfg = signing_role(&net, &identity, "oracle_response", 0);
    let start = || launch(&net, "oracle", Some(&identity), &cfg);
    let mut service = start()?;
    let initial = state(&net, "waiting_for_designation", 1).await?;
    assert_eq!(initial["ready"], false);
    assert_eq!(initial["service_active"], false);
    assert_eq!(initial["worker_running"], false);
    assert_eq!(initial["required_signatures"], 0);
    for (i, key) in [&identity, &other, &identity].into_iter().enumerate() {
        let height = designate(&net, Role::Oracle, key, 10 + i as u32).await?;
        let owns = i != 1;
        let current = state(
            &net,
            if owns {
                "running"
            } else {
                "waiting_for_designation"
            },
            height + 1,
        )
        .await?;
        assert_eq!(current["ready"], owns);
        assert_eq!(current["service_active"], owns);
        assert_eq!(current["worker_running"], owns);
        assert_eq!(current["required_signatures"], 1);
        assert_eq!(current["designated"], owns);
        assert_eq!(current["designated_count"], 1);
    }
    service.shutdown()?;
    assert!(!net.root.path().join("oracle/signer.lock").exists());
    let mut service = start()?;
    let resumed = state(&net, "running", 1).await?;
    assert_eq!(resumed["service_active"], true);
    assert_eq!(resumed["worker_running"], true);
    assert_eq!(resumed["required_signatures"], 1);
    service.shutdown()?;
    net.owner.shutdown()
}

async fn signed_root(net: &Network, first: u64, keys: &[ECPoint]) -> Result<u64> {
    let mut last = serde_json::Value::Null;
    for _ in 0..65 {
        last = net.rpc(1, "getstateheight", json!([])).await?;
        if let Some(index) = last["validatedrootindex"].as_u64().filter(|&h| h >= first) {
            let root = net.rpc(1, "getstateroot", json!([index])).await?;
            ensure!(root["index"] == index, "wrong signed root index");
            let witness = &root["witnesses"][0];
            let actual = Base64::decode(
                witness["verification"]
                    .as_str()
                    .context("missing witness contract")?,
            )?;
            let need = neo_primitives::consensus::required_signatures(keys.len());
            assert_eq!(actual, Contract::create_multi_sig_redeem_script(need, keys));
            let invocation = Base64::decode(
                witness["invocation"]
                    .as_str()
                    .context("missing invocation")?,
            )?;
            assert_eq!(invocation.len(), need * 66);
            eprintln!(
                "an independent node persisted the signed root for {index} ({need} signatures)"
            );
            return Ok(index);
        }
        sleep(Duration::from_millis(500)).await;
    }
    bail!("no signed root from {first}, observer reported {last}")
}

#[tokio::test]
#[ignore = "two local processes, real designation, StateService votes and signed root propagation"]
async fn state_validator_signs_only_during_designation() -> Result<()> {
    let mut net = Network::init(1)?;
    let identity = KeyPair::generate()?;
    let other = KeyPair::generate()?;
    net.start().await?;
    net.ready(1, 0).await?;
    let cfg = signing_role(&net, &identity, "state_root", 0);
    let start = || launch(&net, "state-validator", Some(&identity), &cfg);
    let mut service = start()?;
    let initial = state(&net, "waiting_for_designation", 1).await?;
    assert!(initial["voting"]["last_vote"].is_null());
    assert_eq!(initial["worker_running"], true);
    assert_eq!(initial["service_active"], false);
    assert_eq!(initial["required_signatures"], 0);
    let height = designate(&net, Role::StateValidator, &identity, 30).await?;
    let running = state(&net, "running", height + 1).await?;
    assert_eq!(running["voting"]["synchronized"], true);
    assert_eq!(running["worker_running"], true);
    assert_eq!(running["service_active"], true);
    assert_eq!(running["required_signatures"], 1);
    let keys = [identity.get_public_key_point()?];
    let first = signed_root(&net, height + 1, &keys).await?;
    service.shutdown()?;
    assert!(!net.root.path().join("state-validator/signer.lock").exists());
    let mut service = start()?;
    let restarted = state(&net, "running", first + 1).await?;
    assert_eq!(restarted["ready"], true);
    assert_eq!(restarted["worker_running"], true);
    assert_eq!(restarted["required_signatures"], 1);
    let later = signed_root(&net, first + 1, &keys).await?;
    let replaced = designate(&net, Role::StateValidator, &other, 31).await?;
    let paused = state(&net, "waiting_for_designation", replaced + 1).await?;
    assert_eq!(paused["ready"], false);
    // The voter stays alive to follow new assignments without casting votes.
    assert_eq!(paused["worker_running"], true);
    assert_eq!(paused["service_active"], false);
    assert_eq!(paused["required_signatures"], 1);
    let still = state(&net, "waiting_for_designation", replaced + 4).await?;
    assert_eq!(still["voting"]["last_vote"], paused["voting"]["last_vote"]);
    let latest = net.rpc(1, "getstateheight", json!([])).await?;
    ensure!(
        latest["validatedrootindex"]
            .as_u64()
            .is_some_and(|h| (later..=replaced).contains(&h))
    );
    service.shutdown()?;
    net.owner.shutdown()
}

#[tokio::test]
#[ignore = "real committee designation, two votes fall short, a third completes the witness"]
async fn state_validator_requires_three_of_four_votes() -> Result<()> {
    let mut net = Network::init(1)?;
    let identities = (0..4)
        .map(|_| KeyPair::generate())
        .collect::<Result<Vec<_>, _>>()?;
    let keys = identities
        .iter()
        .map(KeyPair::get_public_key_point)
        .collect::<Result<Vec<_>, _>>()?;
    net.start().await?;
    net.ready(1, 0).await?;
    let join = |slot: u16| {
        let key = &identities[usize::from(slot)];
        launch_at(
            &net,
            "state-validator",
            Some(key),
            &signing_role(&net, key, "state_root", slot),
            slot,
        )
    };
    let mut a = join(0)?;
    let mut b = join(1)?;
    for slot in 0..2 {
        state_at(&net, "waiting_for_designation", 1, slot).await?;
    }
    let height = designate_keys(&net, Role::StateValidator, &identities, 40).await?;
    for slot in 0..2 {
        let partial = state_at(&net, "running", height + 5, slot).await?;
        assert_eq!(partial["designated_count"], 4);
        assert_eq!(partial["required_signatures"], 3);
        assert_eq!(partial["worker_running"], true);
        assert_eq!(partial["service_active"], true);
        ensure!(
            partial["voting"]["last_vote"]
                .as_u64()
                .is_some_and(|h| h > height)
        );
        assert!(partial["voting"]["last_announcement"].is_null());
    }
    let early = net.rpc(1, "getstateheight", json!([])).await?;
    ensure!(early["validatedrootindex"].as_u64().unwrap_or_default() <= height);
    let mut c = join(2)?;
    state_at(&net, "running", height + 5, 2).await?;
    let first = signed_root(&net, height + 1, &keys).await?;
    signed_root(&net, first + 1, &keys).await?;
    c.shutdown()?;
    b.shutdown()?;
    a.shutdown()?;
    net.owner.shutdown()
}
