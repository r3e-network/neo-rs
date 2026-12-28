//! Make one test-only transfer out of a freshly generated, isolated genesis
//! distribution. No production key paths, signing routes or network inputs.
use super::Network;
use anyhow::{Context, Result, ensure};
use neo_cryptography::{Base64, ECPoint, Hex};
use neo_execution::{GasToken, NativeContract};
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::{
    ProtocolSettings,
    contract_scripts::{Contract, get_bft_address},
    payloads::{Signer, Transaction, Witness},
};
use neo_vm::{OpCode, ScriptBuilder};
use neo_wallets::{Nep6Wallet, Wallet};
use serde_json::{Value, json};
use std::fs;
use zeroize::Zeroizing;

pub(super) fn committee(net: &Network) -> Result<Vec<(ECPoint, usize)>> {
    let chain = net.root.path().join("chain");
    let manifest: Value = serde_json::from_slice(&fs::read(chain.join("network.json"))?)?;
    ensure!(manifest["magic"] == net.magic, "wrong generated network");
    let mut identities = Vec::new();
    for (i, raw) in manifest["validators"]
        .as_array()
        .context("committee")?
        .iter()
        .enumerate()
    {
        let key = ECPoint::decode_secp256r1(&Hex::decode(raw.as_str().context("key")?)?)?;
        identities.push((key, i + 1));
    }
    identities.sort_by(|a, b| a.0.cmp(&b.0));
    ensure!(identities.len() == net.size);
    Ok(identities)
}

pub(super) fn signed(net: &Network) -> Result<(String, String)> {
    let public_keys: Vec<_> = committee(net)?.into_iter().map(|(k, _)| k).collect();
    let to = Contract::create_signature_contract(public_keys[0].clone()).script_hash();
    fund(net, to, 12345)
}

pub(super) fn fund(net: &Network, to: UInt160, amount: i64) -> Result<(String, String)> {
    let public_keys: Vec<_> = committee(net)?.into_iter().map(|(k, _)| k).collect();
    let payer = get_bft_address(&public_keys);
    let mut tx = unsigned(payer, to, amount)?;
    sign_payer(net, &mut tx)?;
    wire(&tx)
}

pub(super) fn unsigned(payer: UInt160, to: UInt160, amount: i64) -> Result<Transaction> {
    let mut script = ScriptBuilder::new();
    script.emit_opcode(OpCode::PUSHNULL);
    script.emit_push_int(amount);
    script.emit_push(&to.to_bytes());
    script.emit_push(&payer.to_bytes());
    script.emit_push_int(4);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(15);
    script.emit_push(b"transfer");
    script.emit_push(&GasToken::new().hash().to_bytes());
    script
        .emit_syscall("System.Contract.Call")
        .map_err(|_| anyhow::anyhow!("transfer script"))?;
    script.emit_opcode(OpCode::ASSERT);
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(vec![Signer::new(payer, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_valid_until_block(256);
    tx.set_system_fee(20_000_000);
    tx.set_network_fee(30_000_000);
    tx.set_nonce(0x12345678);
    Ok(tx)
}

pub(super) fn sign_payer(net: &Network, tx: &mut Transaction) -> Result<()> {
    let identities = committee(net)?;
    let chain = net.root.path().join("chain");
    let settings = ProtocolSettings {
        network: net.magic,
        ..ProtocolSettings::default_settings()
    };
    let public_keys: Vec<_> = identities.iter().map(|(k, _)| k.clone()).collect();
    let quorum = neo_consensus::required_signatures(net.size);
    let data = neo_protocol::get_sign_data_vec(tx, net.magic)?;
    let mut invocation = ScriptBuilder::new();
    for (key, i) in identities.into_iter().take(quorum) {
        let directory = chain.join(format!("node-{i}"));
        let password = Zeroizing::new(fs::read_to_string(directory.join("wallet.password"))?);
        let path = directory.join("wallet.json");
        let wallet = Nep6Wallet::open(
            path.to_str().context("test wallet")?,
            &password,
            settings.clone().into(),
        )?;
        let signature = wallet.sign(
            &data,
            &Contract::create_signature_contract(key).script_hash(),
        )?;
        wallet.lock();
        invocation.emit_push(&signature);
    }
    tx.add_witness(Witness::new_with_scripts(
        invocation.to_array(),
        Contract::create_multi_sig_redeem_script(quorum, &public_keys),
    ));
    Ok(())
}

pub(super) fn wire(tx: &Transaction) -> Result<(String, String)> {
    let mut wire = Vec::new();
    tx.serialize_wire_into(&mut wire)?;
    Ok((tx.try_hash()?.to_string(), Base64::encode(wire)))
}

/// The native transfer runs before ABORT. Its receipt must survive a
/// restart or snapshot restore without creating a deposit.
pub(super) fn reverted_credit_wire(net: &Network, recipient: UInt160) -> Result<(String, String)> {
    let payer = get_bft_address(&[committee(net)?.remove(0).0]);
    let mut tx = unsigned(payer, recipient, 67890)?;
    let mut script = tx.script().to_vec();
    script.push(OpCode::ABORT as u8);
    tx.set_script(script);
    tx.set_nonce(0x12345679);
    sign_payer(net, &mut tx)?;
    wire(&tx)
}

// A transfer is checked both at first inclusion and after the network resumes.
// Compare confirmations to each response's own tip as other blocks can arrive.
async fn explorer_inclusion(net: &Network, hash: &str, view: &Value) -> Result<u64> {
    let tx = &view["data"];
    let block = net
        .lookup(tx["blockhash"].as_str().context("block hash")?)
        .await?;
    assert_eq!(block["kind"], "block");
    let detail = &block["data"];
    let height = detail["index"].as_u64().context("transfer height")?;
    assert_eq!(detail["time"], tx["blocktime"]);
    assert_eq!(detail["hash"], tx["blockhash"]);
    assert_eq!(detail["tx_count"], 1);
    let entry = &detail["tx"][0];
    for field in [
        "hash",
        "size",
        "sender",
        "nonce",
        "sysfee",
        "netfee",
        "validuntilblock",
    ] {
        assert_eq!(entry[field], tx[field], "block transaction {field}");
    }
    let by_height = net.lookup(&height.to_string()).await?;
    assert_eq!(by_height["kind"], "block");
    assert_eq!(&by_height["data"], detail);
    let upper = hash.trim_start_matches("0x").to_ascii_uppercase();
    let by_hash = net.lookup(&upper).await?;
    for response in [view, &by_hash] {
        assert_eq!(response["kind"], "transaction");
        let tip = response["height"].as_u64().context("sample height")?;
        ensure!(tip >= height, "transaction above the sampled tip");
        assert_eq!(response["data"]["hash"], hash);
        assert_eq!(response["data"]["blockhash"], detail["hash"]);
        assert_eq!(response["data"]["confirmations"], tip - height + 1);
    }
    let page = net.explorer_read(&format!("blocks/{height}")).await?;
    assert_eq!(page["kind"], "blocks");
    let rows = page["data"].as_array().context("block page")?;
    assert_eq!(rows.len() as u64, (height + 1).min(8));
    for field in ["index", "hash", "time", "primary", "size", "tx_count"] {
        assert_eq!(rows[0][field], detail[field], "block summary {field}");
    }
    assert!(rows[0].get("tx").is_none());
    if height > 0 {
        assert_eq!(rows[1]["hash"], detail["previousblockhash"]);
    }
    Ok(height)
}

// The transaction index can precede the corresponding application log.
pub(super) async fn check_execution(net: &Network, hash: &str, expected: &str) -> Result<()> {
    for _ in 0..40 {
        let view = net.lookup(hash).await?;
        if view["kind"] == "transaction" {
            let tx = &view["data"];
            assert_eq!(tx["hash"], hash);
            match tx["execution_evidence"].as_str() {
                Some("consistent" | "log_only") => {
                    assert_eq!(tx["vmstate"], expected);
                    return Ok(());
                }
                Some("ledger_only") => assert_eq!(tx["vmstate"], expected),
                Some("unknown") => assert!(tx["vmstate"].is_null()),
                _ => anyhow::bail!("unexpected explorer execution evidence for {hash}: {tx}"),
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    anyhow::bail!("explorer did not report {expected} for {hash}")
}

pub(super) async fn verify(net: &Network, hash: &str) -> Result<()> {
    let mut observed = None;
    for _ in 0..100 {
        let view = net.lookup(hash).await?;
        if view["kind"] == "transaction" {
            observed = Some(view);
            break;
        }
        ensure!(view["kind"] == "missing", "unexpected view {view}");
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    let view = observed.context("transaction not confirmed on the devnet")?;
    let tx = &view["data"];
    assert_eq!(tx["hash"], hash);
    assert_eq!(tx["sysfee"], "20000000");
    assert_eq!(tx["netfee"], "30000000");
    assert_eq!(tx["nonce"], 0x12345678);
    let height = explorer_inclusion(net, hash, &view).await?;
    if net.size > 1 {
        // The explorer can already see this transaction on the leading
        // validator. Compare all RPCs once every member has persisted it.
        net.ready(net.size, height.saturating_sub(1)).await?;
    }
    for i in 1..=net.size {
        let raw = net.rpc(i, "getrawtransaction", json!([hash, true])).await?;
        for field in [
            "hash",
            "sender",
            "blockhash",
            "size",
            "nonce",
            "netfee",
            "sysfee",
            "blocktime",
            "validuntilblock",
        ] {
            assert!(!tx[field].is_null(), "{field}");
            assert_eq!(raw[field], tx[field], "node {i}, {field}");
        }
        let log = net.confirmed_log(i, hash).await?;
        assert_eq!(log["executions"][0]["vmstate"], "HALT", "node {i}");
    }
    check_execution(net, hash, "HALT").await
}
