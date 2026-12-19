//! Structured transaction and block trace builder (`debug_traceTransaction` /
//! `debug_traceBlock` and `.neodbg`-compatible export).
//!
//! Combines the bounded invocation call tree from [`crate::diagnostic::Diagnostic`]
//! with storage slot before/after diffs and extracted NEP-17/NEP-11 `Transfer`
//! flows without altering consensus execution.

use crate::diagnostic::Diagnostic;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One storage slot change captured during transaction execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageDiffEntry {
    /// Contract ID owning the storage slot.
    pub contract_id: i32,
    /// Hex-encoded key suffix (excluding 4-byte LE contract ID).
    pub key_hex: String,
    /// Hex-encoded pre-state value (`None` if key was absent).
    pub before_hex: Option<String>,
    /// Hex-encoded post-state value (`None` if key was deleted).
    pub after_hex: Option<String>,
}

/// One internal asset transfer extracted from execution notifications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceTransfer {
    /// Emitting token contract script hash (`0x...`).
    pub asset: String,
    /// Sender script hash (`None` for mint).
    pub from: Option<String>,
    /// Recipient script hash (`None` for burn).
    pub to: Option<String>,
    /// Decimal string amount (or token count for NEP-11).
    pub amount: String,
    /// Optional hex-encoded NFT token ID for NEP-11 transfers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_id_hex: Option<String>,
}

/// Structured trace payload returned by `debug_traceTransaction`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionTrace {
    /// Transaction hash (`0x...`), if known.
    pub tx_hash: Option<String>,
    /// Final VM state (`HALT`, `FAULT`, ...).
    pub vm_state: String,
    /// Gas consumed in datoshi.
    pub gas_consumed: i64,
    /// Optional VM fault exception message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exception: Option<String>,
    /// Hierarchical call frame tree captured by [`Diagnostic`].
    pub call_tree: Value,
    /// Ordered storage before/after diffs.
    pub storage_diffs: Vec<StorageDiffEntry>,
    /// Extracted internal NEP-17/NEP-11 transfers.
    pub transfers: Vec<TraceTransfer>,
}

/// Structured block-level trace payload returned by `debug_traceBlock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockTrace {
    /// Block index.
    pub block_index: u32,
    /// Block hash (`0x...`).
    pub block_hash: String,
    /// Per-transaction traces in deterministic block order.
    pub transactions: Vec<TransactionTrace>,
}

/// Extracts structured NEP-17 and NEP-11 `Transfer` flows from RPC-style
/// notification JSON objects (`{"contract","eventname","state":{"type":"Array","value":[...]}}`).
#[must_use]
pub fn extract_transfers_from_notifications(notifications: &[Value]) -> Vec<TraceTransfer> {
    let mut transfers = Vec::new();
    for notif in notifications {
        if notif.get("eventname").and_then(Value::as_str) != Some("Transfer") {
            continue;
        }
        let Some(asset) = notif.get("contract").and_then(Value::as_str) else {
            continue;
        };
        let Some(values) = notif
            .get("state")
            .and_then(|s| s.get("value"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        if values.len() != 3 && values.len() != 4 {
            continue;
        }
        let from = values[0]
            .get("value")
            .and_then(Value::as_str)
            .map(str::to_string);
        let to = values[1]
            .get("value")
            .and_then(Value::as_str)
            .map(str::to_string);
        let amount = values[2]
            .get("value")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        let token_id_hex = (values.len() == 4)
            .then(|| {
                values[3]
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .flatten();
        transfers.push(TraceTransfer {
            asset: asset.to_string(),
            from,
            to,
            amount,
            token_id_hex,
        });
    }
    transfers
}

/// Builds a [`TransactionTrace`] from a completed [`Diagnostic`] run.
#[must_use]
pub fn build_transaction_trace(
    tx_hash: Option<String>,
    vm_state: &str,
    gas_consumed: i64,
    exception: Option<String>,
    diagnostic: &Diagnostic,
    storage_diffs: Vec<StorageDiffEntry>,
    notifications: &[Value],
) -> TransactionTrace {
    let call_tree = diagnostic.trace_root_json(Some(64));
    let transfers = extract_transfers_from_notifications(notifications);
    TransactionTrace {
        tx_hash,
        vm_state: vm_state.to_string(),
        gas_consumed,
        exception,
        call_tree,
        storage_diffs,
        transfers,
    }
}

/// Exports a [`TransactionTrace`] as a compact `.neodbg`-compatible JSON envelope
/// ready for offline inspection or debugger replay tooling.
#[must_use]
pub fn to_neodbg_envelope(trace: &TransactionTrace) -> Value {
    json!({
        "format": "neodbg-trace-v1",
        "txHash": trace.tx_hash,
        "state": trace.vm_state,
        "gasConsumed": trace.gas_consumed,
        "exception": trace.exception,
        "callTree": trace.call_tree,
        "storageDiffs": trace.storage_diffs,
        "transfers": trace.transfers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_trace_extracting_nep17_and_nep11_transfers_and_neodbg_json() {
        let notifications = vec![
            json!({
                "contract": "0xd2a4cff31913016155e38e474a2c06d08be276cf",
                "eventname": "Transfer",
                "state": {
                    "type": "Array",
                    "value": [
                        { "type": "ByteString", "value": "from_b64" },
                        { "type": "ByteString", "value": "to_b64" },
                        { "type": "Integer", "value": "100000000" }
                    ]
                }
            }),
            json!({
                "contract": "0x1111111111111111111111111111111111111111",
                "eventname": "Transfer",
                "state": {
                    "type": "Array",
                    "value": [
                        { "type": "Any", "value": null },
                        { "type": "ByteString", "value": "mint_to" },
                        { "type": "Integer", "value": "1" },
                        { "type": "ByteString", "value": "deadbeef" }
                    ]
                }
            }),
            json!({
                "contract": "0x2222222222222222222222222222222222222222",
                "eventname": "Approval",
                "state": { "type": "Array", "value": [] }
            }),
        ];

        let diagnostic = Diagnostic::new();
        let diff = vec![StorageDiffEntry {
            contract_id: -6,
            key_hex: "14aa".to_string(),
            before_hex: Some("01".to_string()),
            after_hex: Some("02".to_string()),
        }];
        let trace = build_transaction_trace(
            Some("0xabcd".to_string()),
            "HALT",
            4200,
            None,
            &diagnostic,
            diff,
            &notifications,
        );
        assert_eq!(trace.transfers.len(), 2);
        assert_eq!(trace.transfers[0].amount, "100000000");
        assert!(trace.transfers[0].token_id_hex.is_none());
        assert!(trace.transfers[1].from.is_none());
        assert_eq!(trace.transfers[1].token_id_hex.as_deref(), Some("deadbeef"));

        let neodbg = to_neodbg_envelope(&trace);
        assert_eq!(neodbg["format"], "neodbg-trace-v1");
        assert_eq!(neodbg["state"], "HALT");
        assert_eq!(neodbg["gasConsumed"], 4200);
        assert_eq!(neodbg["storageDiffs"].as_array().expect("diffs").len(), 1);
    }
}
