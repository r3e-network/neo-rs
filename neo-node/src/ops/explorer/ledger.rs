//! A bounded projection of committed ledger records. Single-node requests
//! share one storage snapshot. A devnet request pins a verified child tip
//! for all records and confirmation counts even if new blocks arrive.

use super::{Query, Source};
use crate::ops::devnet::{LocalReader, VerifiedTip};
use anyhow::{Context, Result, ensure};
use neo_execution::{LedgerContract, native::ledger_contract::HashOrIndex};
use neo_primitives::{UInt256, codec::Serializable};
use neo_protocol::payloads::Transaction;
use neo_rpc_server::{checked_block, read_transaction_receipt};
use neo_storage::persistence::StoreCache;
use neo_system::NeoSystem;
use serde_json::{Value, json};

const PAGE_SIZE: u32 = 8;

fn page(first: Option<u32>, tip: u32) -> impl Iterator<Item = u32> {
    let upper = first.unwrap_or(tip).min(tip);
    (upper.saturating_sub(PAGE_SIZE - 1)..=upper).rev()
}

fn output(network: u32, tip: u32, kind: &str, detail: Value) -> Value {
    json!({"network":network,"height":tip,"kind":kind,"data":detail})
}

fn summary(tx: &Transaction, version: u8) -> Result<Value> {
    Ok(json!({
        "hash":tx.try_hash()?.to_string(),"size":tx.size(),"nonce":tx.nonce(),
        "sender":tx.sender().map(|s|s.to_address_with_version(version)),
        "sysfee":tx.system_fee().to_string(),"netfee":tx.network_fee().to_string(),
        "validuntilblock":tx.valid_until_block(),
    }))
}

struct View<'a> {
    ledger: LedgerContract,
    store: &'a StoreCache,
    address_version: u8,
    tip: u32,
}

impl View<'_> {
    fn block(&self, hash: UInt256, index: Option<u32>, details: bool) -> Result<Option<Value>> {
        let Some(trimmed) = checked_block(&self.ledger, self.store, hash, index, self.tip)? else {
            return Ok(None);
        };
        let header = &trimmed.header;
        let full = self.ledger.get_block(self.store, HashOrIndex::Hash(hash))?;
        let mut value = json!({
            "index":header.index(),"hash":hash.to_string(),"time":header.timestamp(),
            "primary":header.primary_index(),"size":full.as_ref().map(Serializable::size),
            "tx_count":trimmed.hashes.len(),
        });
        if details {
            value["previousblockhash"] = json!(header.prev_hash().to_string());
            value["merkleroot"] = json!(header.merkle_root().to_string());
            value["nextconsensus"] = json!(
                header
                    .next_consensus()
                    .to_address_with_version(self.address_version)
            );
            value["tx"] = Value::Array(if let Some(block) = full {
                block
                    .transactions
                    .iter()
                    .map(|tx| summary(tx, self.address_version))
                    .collect::<Result<Vec<_>>>()?
            } else {
                trimmed
                    .hashes
                    .into_iter()
                    .map(|id| json!({"hash":id.to_string()}))
                    .collect()
            });
        }
        Ok(Some(value))
    }
}

fn local(system: &NeoSystem, query: Query) -> Result<Value> {
    let store = system.try_read_snapshot()?;
    let ledger = LedgerContract::new();
    let tip = ledger.current_index(&store)?;
    let view = View {
        ledger,
        store: &store,
        address_version: system.settings().address_version,
        tip,
    };
    let result = |kind, detail| output(system.settings().network, tip, kind, detail);
    let (hash, index) = match query {
        Query::Blocks(first) => {
            let mut blocks = Vec::new();
            for index in page(first, tip) {
                let hash = view
                    .ledger
                    .get_block_hash_by_index(&store, index)?
                    .context("missing index")?;
                blocks.push(
                    view.block(hash, Some(index), false)?
                        .context("missing block")?,
                );
            }
            return Ok(result("blocks", Value::Array(blocks)));
        }
        Query::Height(index) if index <= tip => (
            view.ledger.get_block_hash_by_index(&store, index)?,
            Some(index),
        ),
        Query::Hash(hash) => (Some(hash), None),
        Query::Height(_) => (None, None),
    };
    if let Some(id) = hash {
        if let Some(block) = view.block(id, index, true)? {
            return Ok(result("block", block));
        }
        if matches!(query, Query::Hash(_))
            && let (_, Some(receipt)) = read_transaction_receipt(system, store, id)?
        {
            // Only project public transaction fields, even when the optional
            // application log carries exception text or notification payloads.
            let mut tx = match &receipt.transaction {
                Some(body) => summary(body, system.settings().address_version)?,
                None => json!({"hash":id.to_string()}),
            };
            tx["blockindex"] = json!(receipt.block_index);
            tx["blockhash"] = json!(receipt.block_hash.map(|h| h.to_string()));
            tx["blocktime"] = json!(receipt.block_time);
            tx["confirmations"] = json!(receipt.confirmations);
            tx["vmstate"] = json!(receipt.vmstate);
            tx["execution_evidence"] = json!(receipt.execution_evidence);
            return Ok(result("transaction", tx));
        }
    }
    Ok(result("missing", Value::Null))
}

fn project(raw: &Value, fields: &[&str]) -> Value {
    let mut result = json!({});
    for &key in fields {
        result[key] = raw[key].clone();
    }
    result
}
const TX_FIELDS: &[&str] = &[
    "hash",
    "size",
    "nonce",
    "sender",
    "sysfee",
    "netfee",
    "validuntilblock",
];

async fn member_block(
    reader: &LocalReader,
    port: u16,
    id: Value,
    details: bool,
) -> Result<Option<Value>> {
    let Some(raw) = reader.read(port, "getblock", json!([id, true])).await? else {
        return Ok(None);
    };
    ensure!(
        raw["hash"]
            .as_str()
            .and_then(super::lookup)
            .is_some_and(|q| matches!(q, Query::Hash(_)))
            && raw["index"]
                .as_u64()
                .is_some_and(|height| u32::try_from(height).is_ok())
            && raw["time"].as_u64().is_some()
            && (raw["hash"] == id || raw["index"] == id),
        "unexpected block"
    );
    let mut block = project(&raw, &["index", "hash", "time", "primary", "size"]);
    let items = raw["tx"].as_array().context("invalid transaction list")?;
    block["tx_count"] = json!(items.len());
    if details {
        for field in ["previousblockhash", "merkleroot", "nextconsensus"] {
            block[field] = raw[field].clone();
        }
        block["tx"] = Value::Array(items.iter().map(|tx| project(tx, TX_FIELDS)).collect());
    }
    Ok(Some(block))
}

fn included_transaction(block: &Value, hash: &Value, tip: u32) -> Result<Option<Value>> {
    let index = block["index"].as_u64().context("missing block index")?;
    if index > u64::from(tip) {
        return Ok(None);
    }
    let tx = block["tx"]
        .as_array()
        .and_then(|items| items.iter().find(|tx| tx["hash"] == *hash))
        .context("transaction not in its reported block")?;
    let mut item = project(tx, TX_FIELDS);
    item["blockhash"] = block["hash"].clone();
    item["blocktime"] = block["time"].clone();
    item["confirmations"] = json!(u64::from(tip) - index + 1);
    Ok(Some(item))
}

#[derive(Debug, PartialEq, Eq)]
enum Inclusion {
    Missing,
    At(u32),
    Ahead(u32),
}

/// Validate the bounded receipt before projecting it. This endpoint never
/// forwards a child node's scripts, exception text or arbitrary log data.
fn receipt_height(raw: &Value, id: &Value, tip: u32) -> Result<Inclusion> {
    let current: u32 = serde_json::from_value(raw["current_height"].clone())?;
    ensure!(
        raw["txid"] == *id && current >= tip,
        "unexpected transaction receipt"
    );
    let state = &raw["vmstate"];
    let evidence = raw["execution_evidence"]
        .as_str()
        .context("missing execution evidence")?;
    let terminal = state == "HALT" || state == "FAULT";
    ensure!(
        raw.get("vmstate").is_some()
            && match evidence {
                "consistent" | "ledger_only" | "log_only" | "conflict" => terminal,
                "invalid_ledger" | "unknown" => state.is_null(),
                "ambiguous_log" => state.is_null() || terminal,
                _ => false,
            },
        "inconsistent execution evidence"
    );
    let hash = raw.get("blockhash").context("missing hash field")?;
    let time = raw.get("blocktime").context("missing time field")?;
    let available = raw["transaction_available"]
        .as_bool()
        .context("missing body indicator")?;
    if raw["status"] == "not_found" {
        ensure!(
            !available
                && raw["confirmations"] == 0
                && raw["blockindex"].is_null()
                && hash.is_null()
                && time.is_null()
                && evidence == "unknown",
            "unexpected data on a ledger miss"
        );
        return Ok(Inclusion::Missing);
    }
    let index: u32 = serde_json::from_value(raw["blockindex"].clone())?;
    ensure!(
        raw["status"] == "confirmed"
            && index <= current
            && raw["confirmations"] == u64::from(current - index) + 1
            && (hash.is_null()
                || hash
                    .as_str()
                    .and_then(super::lookup)
                    .is_some_and(|q| matches!(q, Query::Hash(_))))
            && (time.is_null() || time.is_u64())
            && (available || matches!(evidence, "unknown" | "ambiguous_log" | "log_only")),
        "inconsistent transaction inclusion"
    );
    Ok(if index > tip {
        Inclusion::Ahead(index)
    } else {
        Inclusion::At(index)
    })
}

impl LocalReader {
    /// Pin each result to one verified sample. If a transaction was just
    /// persisted, wait once and reread its receipt at a covering checkpoint.
    pub(crate) async fn confirmed_transaction(
        &self,
        sample: &mut VerifiedTip,
        id: &Value,
    ) -> Result<Option<(u32, Value)>> {
        let mut raw = self.receipt(sample.rpc, id).await?;
        let index = match receipt_height(&raw, id, sample.height)? {
            Inclusion::Missing => return Ok(None),
            Inclusion::At(index) => index,
            Inclusion::Ahead(index) => {
                let next = self.covering_tip(sample, index).await?;
                let updated = self.receipt(next.rpc, id).await?;
                ensure!(
                    receipt_height(&updated, id, next.height)? == Inclusion::At(index)
                        && updated["blockhash"] == raw["blockhash"],
                    "transaction inclusion changed before sampling"
                );
                *sample = next;
                raw = updated;
                index
            }
        };
        let (port, tip) = (sample.rpc, sample.height);
        let mut item =
            json!({"hash":id, "blockindex":index, "confirmations":u64::from(tip - index) + 1});
        if !raw["blockhash"].is_null() {
            let hash = self.block_hash(port, index).await?;
            ensure!(raw["blockhash"] == hash, "transaction block changed");
            if raw["transaction_available"] == true && !raw["blocktime"].is_null() {
                let block = member_block(self, port, json!(hash), true)
                    .await?
                    .context("missing transaction block")?;
                ensure!(
                    block["index"] == index && block["time"] == raw["blocktime"],
                    "inconsistent receipt block"
                );
                item =
                    included_transaction(&block, id, tip)?.context("transaction above sample")?;
                item["blockindex"] = json!(index);
            }
        }
        for field in ["blockhash", "blocktime", "vmstate", "execution_evidence"] {
            item[field] = raw[field].clone();
        }
        Ok(Some((index, item)))
    }
}

async fn remote(reader: &LocalReader, sample: &mut VerifiedTip, query: Query) -> Result<Value> {
    let (port, tip) = (sample.rpc, sample.height);
    let result = |kind, detail| output(reader.magic, tip, kind, detail);
    let id = match query {
        Query::Blocks(first) => {
            let mut blocks = Vec::new();
            for index in page(first, tip) {
                blocks.push(
                    member_block(reader, port, json!(index), false)
                        .await?
                        .context("missing block")?,
                );
            }
            return Ok(result("blocks", Value::Array(blocks)));
        }
        Query::Height(n) if n > tip => return Ok(result("missing", Value::Null)),
        Query::Height(n) => json!(n),
        Query::Hash(h) => json!(h.to_string()),
    };
    if let Some(block) = member_block(reader, port, id.clone(), true).await? {
        if block["index"].as_u64().is_some_and(|n| n > u64::from(tip)) {
            return Ok(result("missing", Value::Null));
        }
        return Ok(result("block", block));
    }
    if matches!(query, Query::Hash(_))
        && let Some((_, item)) = reader.confirmed_transaction(sample, &id).await?
    {
        return Ok(output(reader.magic, sample.height, "transaction", item));
    }
    Ok(result("missing", Value::Null))
}

impl Source {
    pub(super) async fn query(
        &self,
        query: Query,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<Value> {
        match self {
            Self::Node(system) => {
                let system = system.clone();
                // A timeout or disconnected client cannot cancel an in-progress
                // database read. Keep counting it until its snapshot is dropped.
                tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    local(&system, query)
                })
                .await?
            }
            Self::Devnet(reader) => {
                let mut tip = reader.verified_tip().await?;
                let view = remote(reader, &mut tip, query).await?;
                reader.verify_checkpoint(&tip).await?;
                ensure!(reader.still_current(&tip), "network changed during read");
                Ok(view)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compact_history_is_an_inclusion_even_without_a_block_body_or_log() {
        let mut settings = neo_protocol::ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let hash = UInt256::from([8; 32]);
        let ledger = LedgerContract::new();
        let mut store = system.context().store_snapshot_cache();
        let (key, item) = ledger.encode_transaction_hash_only_entry(&hash, 7).unwrap();
        store.try_update(key, item).unwrap();
        ledger
            .set_current_block_state(store.data_cache(), &UInt256::from([9; 32]), 12)
            .unwrap();
        store.try_commit().unwrap();
        drop(store);
        system.track_local_transaction(hash, 100);
        let result = local(&system, Query::Hash(hash)).unwrap();
        assert_eq!(result["kind"], "transaction");
        let tx = &result["data"];
        assert_eq!(tx["hash"], hash.to_string());
        assert_eq!(tx["blockindex"], 7);
        assert_eq!(tx["confirmations"], 6);
        assert_eq!(tx["execution_evidence"], "unknown");
        for field in ["blockhash", "blocktime", "vmstate"] {
            assert_eq!(tx.get(field), Some(&Value::Null));
        }
        for field in ["nonce", "script", "exception", "witnesses", "stack"] {
            assert!(tx.get(field).is_none());
        }
        assert!(system.is_local_transaction_tracked(&hash));
        system.shutdown().await.unwrap();
    }

    #[test]
    fn only_a_consistent_receipt_can_describe_a_member_transaction() {
        let hash = json!(format!("0x{:064x}", 555));
        let block = json!(format!("0x{:064x}", 123));
        let raw = json!({
            "txid":hash, "status":"confirmed", "blockindex":5, "blocktime":123,
            "blockhash":block, "current_height":9, "confirmations":5,
            "vmstate":"HALT", "execution_evidence":"consistent",
            "transaction_available":true,
        });
        assert_eq!(receipt_height(&raw, &hash, 5).unwrap(), Inclusion::At(5));
        assert_eq!(receipt_height(&raw, &hash, 9).unwrap(), Inclusion::At(5));
        assert_eq!(receipt_height(&raw, &hash, 4).unwrap(), Inclusion::Ahead(5));
        assert!(receipt_height(&raw, &hash, 10).is_err());
        assert!(receipt_height(&raw, &block, 7).is_err());
        for (field, value) in [
            ("status", json!("mempool")),
            ("blockhash", json!("broken")),
            ("blocktime", json!(-1)),
            ("confirmations", json!(0)),
            ("confirmations", json!(4)),
            ("blockindex", json!(8)),
            ("blockindex", json!(10)),
            ("vmstate", json!("BREAK")),
            ("vmstate", Value::Null),
            ("execution_evidence", json!("unknown")),
            ("execution_evidence", json!("other")),
            ("transaction_available", json!(false)),
        ] {
            let mut bad = raw.clone();
            bad[field] = value;
            assert!(receipt_height(&bad, &hash, 7).is_err(), "{field}");
        }
        for evidence in ["conflict", "ambiguous_log", "log_only", "ledger_only"] {
            let mut other = raw.clone();
            other["execution_evidence"] = json!(evidence);
            assert_eq!(receipt_height(&other, &hash, 7).unwrap(), Inclusion::At(5));
        }
        let mut compact = raw;
        compact["blockhash"] = Value::Null;
        compact["blocktime"] = Value::Null;
        compact["vmstate"] = Value::Null;
        compact["transaction_available"] = json!(false);
        compact["execution_evidence"] = json!("unknown");
        assert_eq!(
            receipt_height(&compact, &hash, 7).unwrap(),
            Inclusion::At(5)
        );
        compact["status"] = json!("not_found");
        assert!(receipt_height(&compact, &hash, 7).is_err());
        compact["blockindex"] = Value::Null;
        compact["confirmations"] = json!(0);
        assert_eq!(
            receipt_height(&compact, &hash, 7).unwrap(),
            Inclusion::Missing
        );
    }

    #[test]
    fn transaction_confirmation_uses_the_sampled_tip_and_actual_inclusion() {
        let hash = json!(format!("0x{:064x}", 555));
        let block = json!({
            "hash": format!("0x{:064x}", 77),
            "index": 5, "time": 500,
            "tx": [{ "hash":hash, "sysfee": "100000", "witnesses": [], "script": "private" }],
        });
        assert!(included_transaction(&block, &hash, 4).unwrap().is_none());
        let view = included_transaction(&block, &hash, 5).unwrap().unwrap();
        assert_eq!(view["confirmations"], 1);
        assert_eq!(view["blockhash"], block["hash"]);
        assert_eq!(view["blocktime"], 500);
        assert_eq!(view["sysfee"], "100000");
        assert!(view.get("witnesses").is_none() && view.get("script").is_none());
        assert_eq!(
            included_transaction(&block, &hash, 8).unwrap().unwrap()["confirmations"],
            4
        );
        assert!(included_transaction(&block, &json!("missing"), 8).is_err());
        let oldest = json!({"index":0, "tx":block["tx"]});
        assert_eq!(
            included_transaction(&oldest, &hash, u32::MAX)
                .unwrap()
                .unwrap()["confirmations"],
            1u64 << 32
        );
    }

    #[test]
    fn latest_pages_clamp_to_the_ledger_without_wrapping() {
        assert_eq!(page(None, 0).collect::<Vec<_>>(), vec![0]);
        assert_eq!(page(Some(1), 100).collect::<Vec<_>>(), vec![1, 0]);
        assert_eq!(
            page(Some(100), 8).collect::<Vec<_>>(),
            vec![8, 7, 6, 5, 4, 3, 2, 1]
        );
        assert_eq!(page(None, u32::MAX).last(), Some(u32::MAX - 7));
    }
}
