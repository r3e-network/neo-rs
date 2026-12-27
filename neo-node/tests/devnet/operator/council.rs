//! Inspect a fully signed committee call while the full node is still at genesis.
use super::{Network, get, review, transfer};
use anyhow::{Context, Result};
use neo_execution::{NativeContract, NeoToken};
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::{
    contract_scripts::{Contract, get_bft_address},
    payloads::{Signer, Transaction},
};
use neo_vm::{OpCode, ScriptBuilder};
use reqwest::StatusCode;
use serde_json::{Value, json};

fn signed_call(net: &Network, payer: UInt160) -> Result<(String, String)> {
    let mut script = ScriptBuilder::new();
    script.emit_push_int(100_000_000);
    script.emit_push_int(1);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(15);
    script.emit_push(b"setGasPerBlock");
    script.emit_push(&NeoToken::new().hash().to_bytes());
    script
        .emit_syscall("System.Contract.Call")
        .map_err(|_| anyhow::anyhow!("committee call"))?;
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(vec![Signer::new(payer, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_valid_until_block(256);
    tx.set_system_fee(20_000_000);
    tx.set_network_fee(30_000_000);
    tx.set_nonce(0x12345679);
    transfer::sign_payer(net, &mut tx)?;
    transfer::wire(&tx)
}

async fn inspect(net: &Network, hash: &str, detail: &Value, expected: StatusCode) -> Result<Value> {
    let revision = detail["review_revision"]
        .as_str()
        .context("review revision")?;
    let response = net
        .client
        .post(format!("{}/api/council/inspect-pending", net.web()))
        .headers(net.headers.clone())
        .json(&json!({"hash":hash, "review_revision":revision}))
        .send()
        .await?;
    let status = response.status();
    let body = response.json::<Value>().await?;
    assert_eq!(status, expected, "{}", body["error"]);
    for field in ["challenge", "ticket", "submission_ticket"] {
        assert!(body.get(field).is_none(), "unexpected {field}");
    }
    Ok(body)
}

pub(super) async fn inspect_pending(
    net: &Network,
    transfer_detail: &Value,
    #[cfg(all(feature = "admin", feature = "mcp"))] agents: &super::agent_checks::Agents,
) -> Result<()> {
    let node = get(net, "overview").await?;
    assert_eq!(node["role"], "full");
    assert_eq!(node["snapshot"]["storage_backend"], "memory");
    assert_eq!(node["capabilities"]["council"], false);
    assert_eq!(node["capabilities"]["sign"], false);
    let keys: Vec<_> = transfer::committee(net)?
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(keys.len(), 1);
    // Genesis pays the 1-of-1 committee contract.
    let payer = Contract::create_multi_sig_contract(1, &keys).script_hash();
    assert_eq!(payer, get_bft_address(&keys));
    let (hash, raw) = signed_call(net, payer)?;
    let path = format!("mempool/transaction/{hash}");
    let outcome = |expected: &'static str| {
        super::outcome(
            net,
            &hash,
            expected,
            #[cfg(all(feature = "admin", feature = "mcp"))]
            &agents.read,
        )
    };
    // Reuse the other transaction's well-formed revision to exercise both
    // absence and revision mismatch independently of request validation.
    inspect(net, &hash, transfer_detail, StatusCode::NOT_FOUND).await?;
    let missing = outcome("not_found").await?;
    assert_eq!(missing["current_height"], 0);
    assert!(missing["vmstate"].is_null());
    net.rpc(1, "sendrawtransaction", json!([raw])).await?;
    let pending = outcome("mempool_verified").await?;
    assert_eq!(pending["blocks_until_expiry"], 256);
    assert!(pending["vmstate"].is_null());
    let detail = get(net, &path).await?;
    assert_eq!(detail["status"], "verified");
    assert_eq!(detail["council_candidate"], true);
    inspect(net, &hash, transfer_detail, StatusCode::CONFLICT).await?;
    let report = inspect(net, &hash, &detail, StatusCode::OK).await?;
    assert_eq!(report["read_only"], true);
    assert!(
        report["review_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    let now = node["server_time_unix"].as_u64().context("node time")?;
    assert!(report["expires_at"].as_u64().is_some_and(|t| t > now));
    assert!(report["signals"]["tight_system_fee"].is_boolean());
    assert!(report["signals"]["tight_network_fee"].is_boolean());
    let tx = &report["transaction"];
    assert_eq!(tx["source"], "mempool");
    assert_eq!(tx["hash"], hash);
    assert_eq!(tx["review_revision"], detail["review_revision"]);
    assert_eq!(tx["network_magic"], net.magic);
    assert_eq!(tx["block_height"], 0);
    assert_eq!(tx["block_hash"], pending["tip_hash"]);
    assert_eq!(tx["valid_until_block"], 256);
    assert_eq!(tx["committee_hash"], payer.to_string());
    assert_eq!(tx["threshold"], 1);
    assert_eq!(tx["signature_count"], 1);
    assert_eq!(tx["calls"][0]["method"], "setGasPerBlock");
    assert_eq!(tx["calls"][0]["current"], "500000000");
    assert_eq!(tx["calls"][0]["arguments"], json!(["100000000"]));
    assert_eq!(tx["issuance"]["direction"], "decrease");
    assert_eq!(tx["simulation"]["vmstate"], "HALT");
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agents.check_council(&detail, Some(tx)).await?;

    // The simulation must leave both the ledger and local pool intact.
    let rate = net
        .rpc(
            1,
            "invokefunction",
            json!([NeoToken::new().hash().to_string(), "getGasPerBlock", []]),
        )
        .await?;
    assert_eq!(rate["state"], "HALT");
    assert_eq!(rate["stack"][0]["value"], tx["calls"][0]["current"]);
    assert_eq!(net.lookup(&hash).await?["kind"], "missing");
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([hash]));
    let hold = review(
        net,
        &hash,
        json!({"action":"hold_until_expiry"}),
        StatusCode::OK,
    )
    .await?;
    let held = get(net, &path).await?;
    assert_eq!(held["hold"]["id"], hold["id"]);
    assert_eq!(held["status"], "held");
    let paused = outcome("held").await?;
    assert_eq!(paused["valid_until_block"], tx["valid_until_block"]);
    assert!(paused["vmstate"].is_null());
    assert_ne!(held["review_revision"], detail["review_revision"]);
    inspect(net, &hash, &held, StatusCode::CONFLICT).await?;
    #[cfg(all(feature = "admin", feature = "mcp"))]
    agents.check_council(&held, None).await?;
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([]));
    let released = review(
        net,
        &hash,
        json!({"action":"release","id":hold["id"]}),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(released["outcome"], "admitted");
    let restored = outcome("mempool_verified").await?;
    assert_eq!(restored["tip_hash"], pending["tip_hash"]);
    assert!(restored["vmstate"].is_null());
    assert_eq!(net.rpc(1, "getrawmempool", json!([])).await?, json!([hash]));
    // Leave the pool empty for the independent payment review.
    let again = review(
        net,
        &hash,
        json!({"action":"hold_until_expiry"}),
        StatusCode::OK,
    )
    .await?;
    assert_ne!(again["id"], hold["id"]);
    Ok(())
}
