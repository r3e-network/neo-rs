//! Single-member observations. The ledger height is pinned, the pool is live.

use super::{LocalReader, canonical_hash};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use tokio::time::{Duration, timeout};

fn tx_hash(args: &Value) -> Option<Value> {
    let fields = args.as_object().filter(|fields| fields.len() == 1)?;
    let text = fields.get("tx_hash")?.as_str()?;
    let digits = text.strip_prefix("0x").unwrap_or(text);
    (digits.len() == 64 && digits.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| json!(format!("0x{}", digits.to_ascii_lowercase())))
}

// Verbose getrawtransaction adds all three block fields for persisted
// transactions. A partial record is not evidence of a pending transaction.
fn pending(tx: &Value, id: &Value) -> Result<bool> {
    ensure!(
        tx["hash"] == *id
            && tx["size"].as_u64().is_some_and(|n| n > 0)
            && tx["validuntilblock"]
                .as_u64()
                .is_some_and(|n| u32::try_from(n).is_ok()),
        "incomplete transaction"
    );
    if tx.get("blockhash").is_none()
        && tx.get("blocktime").is_none()
        && tx.get("confirmations").is_none()
    {
        return Ok(true);
    }
    ensure!(
        tx["blockhash"].as_str().is_some_and(canonical_hash)
            && tx["blocktime"].as_u64().is_some()
            && tx["confirmations"].as_u64().is_some_and(|n| n > 0),
        "incomplete confirmation"
    );
    Ok(false)
}

impl LocalReader {
    pub(crate) fn transaction_tool() -> Value {
        json!({
            "name":"neo_get_transaction_status",
            "description":"Check a transaction on the selected devnet member. not_found is local only. mempool does not establish verification. confirmed means inclusion. Check vmstate and execution_evidence separately. A null vmstate is unknown. Review conflict, ambiguous_log or invalid_ledger before acting.",
            "inputSchema":{
                "type":"object","additionalProperties":false,"required":["tx_hash"],
                "properties":{"tx_hash":{"type":"string","pattern":"^(0x)?[0-9a-fA-F]{64}$"}}
            },
            "annotations":{"readOnlyHint":true,"destructiveHint":false,
                           "idempotentHint":true,"openWorldHint":false}
        })
    }

    pub(crate) async fn transaction_status(&self, arguments: Value) -> Result<Value, Value> {
        let id = tx_hash(&arguments).ok_or_else(|| {
            json!({"code":-32602,"reason":"invalid_arguments",
                   "message":"Expected only tx_hash, a 256-bit hexadecimal string"})
        })?;
        // Bound the whole sequence of member reads within the stdio deadline.
        timeout(Duration::from_secs(8), self.observe_transaction(id))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| {
                json!({"code":-32603,"reason":"unavailable",
                       "message":"Devnet transaction view unavailable or changed. Retry after the next sample."})
            })
    }

    async fn observe_transaction(&self, id: Value) -> Result<Value> {
        let mut tip = self.verified_tip().await?;
        let confirmed = self.confirmed_transaction(&mut tip, &id).await?;
        let mut view = json!({
            "network_magic":self.magic,"current_height":tip.height,"tip_hash":tip.hash,
            "txid":id,"status":"not_found","not_found_scope":"selected_member",
            "blockindex":null,"blockhash":null,"confirmations":0,"vmstate":null
        });
        if let Some((index, item)) = confirmed {
            view["status"] = json!("confirmed");
            view["blockindex"] = json!(index);
            for key in [
                "blockhash",
                "blocktime",
                "confirmations",
                "vmstate",
                "execution_evidence",
            ] {
                view[key] = item[key].clone();
            }
        } else if let Some(tx) = self
            .read(tip.rpc, "getrawtransaction", json!([id, true]))
            .await?
        {
            // The transaction may have been committed after the receipt
            // read. Do not turn that race into a pending transaction.
            ensure!(pending(&tx, &id)?, "transaction confirmed during read");
            view["status"] = json!("mempool");
            view["mempool_verified"] = Value::Null;
        }
        // Recheck the original member even if the monitor selected another
        // peer in this generation while the RPC calls were in flight.
        self.verify_checkpoint(&tip).await?;
        ensure!(self.still_current(&tip), "network changed during read");
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn strict_transaction_tool_requires_a_verified_local_view() {
        let tool = LocalReader::transaction_tool();
        assert_eq!(tool["name"], "neo_get_transaction_status");
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        let reader = LocalReader::new(123).unwrap();
        let digits = "AB".repeat(32);
        for args in [
            json!({}),
            json!([digits]),
            json!({"tx_hash":1}),
            json!({"tx_hash":digits,"port":7}),
            json!({"tx_hash":format!("0X{digits}")}),
            json!({"tx_hash":&digits[..63]}),
            json!({"tx_hash":format!("{}g", &digits[..63])}),
        ] {
            let error = reader.transaction_status(args).await.unwrap_err();
            assert_eq!(error["code"], -32602);
            assert_eq!(error["reason"], "invalid_arguments");
        }
        for text in [digits.clone(), format!("0x{digits}")] {
            let args = json!({"tx_hash":text});
            assert_eq!(
                tx_hash(&args).unwrap(),
                format!("0x{}", digits.to_ascii_lowercase())
            );
            let error = reader.transaction_status(args).await.unwrap_err();
            assert_eq!(error["code"], -32603);
            assert_eq!(error["reason"], "unavailable");
            assert!(error["message"].is_string());
        }
    }

    #[test]
    fn only_unknown_transaction_means_missing_on_this_member() {
        let read = |code| {
            LocalReader::read_result("getrawtransaction", json!({"id":1,"error":{"code":code}}))
        };
        assert_eq!(read(-103).unwrap(), None);
        for code in [-101, -105, -109, -32603] {
            assert!(read(code).is_err());
        }
        for reply in [
            json!({"id":1,"result":null}),
            json!({"id":1,"result":{},"error":{"code":-103}}),
            json!({"id":2,"error":{"code":-103}}),
        ] {
            assert!(LocalReader::read_result("getrawtransaction", reply).is_err());
        }
    }

    #[test]
    fn pending_requires_the_requested_transaction_and_no_confirmation_metadata() {
        let id = json!(format!("0x{:064x}", 3));
        let mut tx = json!({"hash":id,"size":200,"validuntilblock":999});
        assert!(pending(&tx, &id).unwrap());
        assert!(pending(&tx, &json!("wrong")).is_err());
        assert!(pending(&json!({"hash":id}), &id).is_err());
        tx["blockhash"] = Value::Null;
        assert!(pending(&tx, &id).is_err());
        tx["blockhash"] = json!(format!("0x{:064x}", 4));
        tx["blocktime"] = json!(123);
        assert!(pending(&tx, &id).is_err());
        tx["confirmations"] = json!(0);
        assert!(pending(&tx, &id).is_err());
        tx["confirmations"] = json!(1);
        assert!(!pending(&tx, &id).unwrap());
    }
}
