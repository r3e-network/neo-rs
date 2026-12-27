//! Exercise the controller against an interval changed on the chain itself.
use super::{Network, election, transfer};
use anyhow::{Context, Result};
use neo_execution::{NativeContract, PolicyContract};
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::{
    contract_scripts::get_bft_address,
    payloads::{Signer, Transaction},
};
use neo_vm::{OpCode, ScriptBuilder};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const INITIAL_MS: u32 = 2_000;
const LONG_MS: u32 = 20_000;

fn setting(net: &Network, payer: UInt160, expires: u32, ms: u32) -> Result<Transaction> {
    let mut script = ScriptBuilder::new();
    script.emit_push_int(i64::from(ms));
    script.emit_push_int(1);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(15);
    script.emit_push(b"setMillisecondsPerBlock");
    script.emit_push(&PolicyContract::new().hash().to_bytes());
    script
        .emit_syscall("System.Contract.Call")
        .map_err(|_| anyhow::anyhow!("Policy call"))?;
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(vec![Signer::new(payer, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_valid_until_block(expires);
    tx.set_system_fee(20_000_000);
    tx.set_network_fee(30_000_000);
    tx.set_nonce(ms);
    transfer::sign_payer(net, &mut tx)?;
    Ok(tx)
}

async fn verify(net: &Network, report: &Value, expected: u32) -> Result<()> {
    assert_eq!(report["configured_block_time_ms"], INITIAL_MS);
    assert_eq!(report["observed_block_time_ms"], expected);
    assert_eq!(report["block_time_ms"], expected);
    assert_eq!(report["ready"], true);
    assert_eq!(report["quorum_eligible"], 4);
    for id in 1..=net.size {
        let version = net.rpc(id, "getversion", json!([])).await?;
        assert_eq!(version["protocol"]["msperblock"], expected, "node {id}");
    }
    let ready = net
        .client
        .get(format!("{}/readyz", net.web()))
        .send()
        .await?;
    assert_eq!(ready.status(), StatusCode::OK);
    Ok(())
}

async fn beyond_initial_window(net: &Network, included: u64) -> Result<Value> {
    let window = 6 * u64::from(INITIAL_MS);
    loop {
        let report = net.ready(net.size, included.saturating_sub(1)).await?;
        let height = report["common_height"].as_u64().context("shared height")?;
        if report["height"] != height {
            sleep(Duration::from_millis(500)).await;
            continue;
        }
        // Prove the age of the actual common tip at sampling time. Simply
        // sleeping 12s after submission could instead observe a newer block.
        let block = net.rpc(1, "getblock", json!([height, true])).await?;
        assert_eq!(block["hash"], report["common_hash"]);
        let sampled = report["updated_at_unix"].as_u64().context("sample time")? * 1000;
        let age = sampled.saturating_sub(block["time"].as_u64().context("block time")?);
        if age > window {
            return Ok(report);
        }
        // The sample time is rounded down to seconds. Recheck after the
        // boundary and recompute the age if another block has appeared.
        sleep(Duration::from_millis(window - age + 1000)).await;
    }
}

pub(super) async fn exercise(net: &Network, initial: &Value) -> Result<()> {
    verify(net, initial, INITIAL_MS).await?;
    // In this four-seat genesis the committee and BFT accounts are both
    // 3-of-4. Prepare both signed transactions before starting the long round.
    let keys: Vec<_> = transfer::committee(net)?
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    let payer = get_bft_address(&keys);
    let height = initial["height"].as_u64().context("initial height")?;
    let expires = u32::try_from(height + 256)?;
    let extend = setting(net, payer, expires, LONG_MS)?;
    let restore = setting(net, payer, expires, INITIAL_MS)?;
    let included = election::confirm(net, &extend).await?;
    let aged = timeout(
        Duration::from_secs(55),
        beyond_initial_window(net, included),
    )
    .await
    .context("no ready four-validator sample past the initial 12s window")??;
    verify(net, &aged, LONG_MS).await?;

    let restored = election::confirm(net, &restore).await?;
    assert!(restored > aged["height"].as_u64().context("long round height")?);
    let next = net.ready(net.size, restored).await?;
    verify(net, &next, INITIAL_MS).await
}
