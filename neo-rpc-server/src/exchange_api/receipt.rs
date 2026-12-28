//! Ledger inclusion and execution results shared by exchange endpoints and
//! the explorer. Never infer a successful execution from inclusion alone.

use super::{checked_block, transaction_execution};
use crate::application_logs::ApplicationLogsService;
use crate::rpc_error::RpcError;
use crate::rpc_helpers::{expect_hex_hash_param, internal_error, state_root_at_height};
use crate::rpc_server::RpcServer;
use neo_execution::native::ledger_contract::{
    LedgerContract, PersistedTransactionState, TransactionConfirmation,
};
use neo_primitives::UInt256;
use neo_protocol::{Hardfork, payloads::Transaction};
use neo_storage::persistence::StoreCache;
use neo_system::NeoSystem;
use neo_system::snapshot_history::SnapshotHistory;
use neo_vm::VmState;
use serde_json::{Value, json};
use std::collections::HashMap;

/// An inclusion from a pinned ledger snapshot. In a compact ledger, the
/// transaction body, block hash or block time can be unavailable independently.
pub struct TransactionReceipt {
    /// Height of the inclusion, not the node's current height.
    pub block_index: u32,
    /// Hash retained in the height index, if available.
    pub block_hash: Option<UInt256>,
    /// Block timestamp in milliseconds when the header is available.
    pub block_time: Option<u64>,
    /// Includes the block that contains the transaction.
    pub confirmations: u64,
    /// Only a terminal execution result, subject to the evidence below.
    pub vmstate: Option<&'static str>,
    /// Agreement, source, or reason to review the execution evidence.
    pub execution_evidence: &'static str,
    /// Whether this height was imported as compact history. Unknown without
    /// a bound snapshot record. This does not describe execution or log coverage.
    pub compact_history: Option<bool>,
    /// Optional transaction for in-process use. Compact imports can reconstruct
    /// the unsigned body with placeholder witnesses.
    pub transaction: Option<Transaction>,
    state_root_validated: Option<bool>,
    pub(super) exception: Option<String>,
}

impl std::fmt::Debug for TransactionReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionReceipt")
            .field("block_index", &self.block_index)
            .field("block_hash", &self.block_hash)
            .field("confirmations", &self.confirmations)
            .field("vmstate", &self.vmstate)
            .field("execution_evidence", &self.execution_evidence)
            .finish_non_exhaustive()
    }
}

impl TransactionReceipt {
    /// The short receipt intentionally excludes exception text, notification
    /// payloads, witnesses, and any local submission or mempool information.
    pub(super) fn summary(&self, hash: UInt256, height: u32) -> Value {
        json!({
            "txid": hash.to_string(),
            "status": "confirmed",
            "current_height": height,
            "blockhash": self.block_hash.map(|h| h.to_string()),
            "blockindex": self.block_index,
            "blocktime": self.block_time,
            "confirmations": self.confirmations,
            "state_root_validated": self.state_root_validated,
            "vmstate": self.vmstate,
            "execution_evidence": self.execution_evidence,
            "transaction_available": self.transaction.is_some(),
            "compact_history": self.compact_history,
            // Never assert that original witnesses are complete from provenance alone.
            "witnesses_may_be_incomplete": (self.compact_history == Some(true)
                && self.transaction.is_some()).then_some(true),
        })
    }
}

pub(super) struct ConfirmedStatus {
    confirmation: TransactionConfirmation,
    block_hash: Option<UInt256>,
    block_time: Option<u64>,
    state_root_validated: Option<bool>,
    compact_history: Option<bool>,
}

/// Validate each retained block once per request, even for a batch of
/// withdrawals in the same block. Keep output positions in request order.
pub(super) fn read_confirmations(
    ledger: &LedgerContract,
    store: &StoreCache,
    hashes: &[UInt256],
    tip: u32,
    network: u32,
) -> Result<Vec<Option<ConfirmedStatus>>, RpcError> {
    let mut grouped = HashMap::<u32, Vec<_>>::new();
    let mut result = Vec::with_capacity(hashes.len());
    for (pos, hash) in hashes.iter().enumerate() {
        result.push(None);
        let Some(confirmation) = ledger
            .get_transaction_confirmation(store, hash)
            .map_err(internal_error)?
        else {
            continue;
        };
        if confirmation.block_index > tip {
            return Err(internal_error(
                "transaction height exceeds the current ledger height",
            ));
        }
        if let Some(state) = &confirmation.state {
            if state.transaction().try_hash().map_err(internal_error)? != *hash {
                return Err(internal_error(
                    "transaction body disagrees with its ledger key",
                ));
            }
            // Legacy deserialization maps unknown bytes to NONE. Only a real
            // NONE can be completed from the log. Use the same strict marker
            // check as the scanner, borrowing bytes from the pinned snapshot.
            if state.vm_state() == VmState::NONE {
                ledger
                    .confirmed_transaction_vm_state(
                        store.data_cache(),
                        hash,
                        confirmation.block_index,
                    )
                    .map_err(internal_error)?;
            }
        }
        grouped
            .entry(confirmation.block_index)
            .or_default()
            .push((pos, confirmation));
    }
    if grouped.is_empty() {
        return Ok(result);
    }
    // Bind the provenance once in the same ledger view as every inclusion.
    // A missing or invalid local record cannot overturn a confirmed result.
    let history = SnapshotHistory::read_bound(store, network, tip)
        .ok()
        .flatten();
    for (index, entries) in grouped {
        let block_hash = ledger
            .get_block_hash_by_index(store, index)
            .map_err(internal_error)?;
        // Even when the height index was pruned, the tip still has a
        // known hash. Use it for validation without fabricating an index.
        let body_hash = match block_hash {
            None if index == tip => Some(ledger.current_hash(store).map_err(internal_error)?),
            other => other,
        };
        let block = match body_hash {
            Some(hash) => checked_block(ledger, store, hash, Some(index), tip)?,
            None => None,
        };
        let state_root_validated =
            state_root_at_height(store, index)?.map(|root| root.witness.is_some());
        let compact_history = history
            .as_ref()
            .map(|h| h.compact_through.is_some_and(|cutoff| index <= cutoff));
        for (pos, confirmation) in entries {
            if block
                .as_ref()
                .is_some_and(|b| !b.hashes.contains(&hashes[pos]))
            {
                return Err(internal_error(
                    "transaction is absent from its indexed block",
                ));
            }
            result[pos] = Some(ConfirmedStatus {
                confirmation,
                block_hash,
                block_time: block.as_ref().map(|b| b.header.timestamp()),
                state_root_validated,
                compact_history,
            });
        }
    }
    Ok(result)
}

/// Consume a pinned snapshot, then consult the application log without
/// retaining a ledger read slot. Returns the snapshot height even on a miss.
/// This read never touches the pending pool or the local relay registry.
pub fn read_transaction_receipt(
    system: &NeoSystem,
    store: StoreCache,
    hash: UInt256,
) -> Result<(u32, Option<TransactionReceipt>), RpcError> {
    let ledger = LedgerContract::new();
    let height = ledger.current_index(&store).map_err(internal_error)?;
    let record = read_confirmations(&ledger, &store, &[hash], height, system.settings().network)?
        .pop()
        .flatten();
    drop(store);
    let receipt = record
        .map(|r| resolve_confirmation(system, hash, height, r))
        .transpose()?;
    Ok((height, receipt))
}

pub(crate) fn get_transaction_receipt(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    let hash = expect_hex_hash_param(params, 0, "transaction receipt")?;
    let system = server.system_ref();
    let store = system.try_read_snapshot().map_err(internal_error)?;
    let (height, receipt) = read_transaction_receipt(system, store, hash)?;
    Ok(match receipt {
        Some(receipt) => receipt.summary(hash, height),
        None => json!({
            "txid": hash.to_string(),
            "status": "not_found",
            "current_height": height,
            "blockhash": null, "blockindex": null, "blocktime": null,
            "confirmations": 0, "state_root_validated": null,
            "vmstate": null, "execution_evidence": "unknown",
            "transaction_available": false,
            "compact_history": null, "witnesses_may_be_incomplete": null,
        }),
    })
}

pub(super) fn resolve_confirmation(
    system: &NeoSystem,
    tx_hash: UInt256,
    current_height: u32,
    record: ConfirmedStatus,
) -> Result<TransactionReceipt, RpcError> {
    let ConfirmedStatus {
        confirmation,
        block_hash,
        block_time,
        state_root_validated,
        compact_history,
    } = record;
    let block_index = confirmation.block_index;
    let tx_state = confirmation.state.as_ref();

    let confirmations =
        u64::from(current_height.checked_sub(block_index).ok_or_else(|| {
            internal_error("transaction height exceeds the current ledger height")
        })?) + 1;

    let log = system
        .get_service::<ApplicationLogsService>()
        .map_err(internal_error)?
        .filter(|logs| !logs.is_disabled())
        .map(|logs| logs.try_get_transaction_log(&tx_hash))
        .transpose()
        .map_err(internal_error)?
        .flatten();
    let execution = log.as_ref().and_then(transaction_execution);
    let log_state = execution
        .and_then(|exec| exec.get("vmstate")?.as_str())
        .and_then(|state| {
            ["HALT", "FAULT"]
                .into_iter()
                .find(|name| name.eq_ignore_ascii_case(state))
        });
    // Only an older NONE record or a compact entry can be completed from
    // the log. A known ledger decision remains visible even when an
    // operator must investigate an index that disagrees with it.
    let stored_state = tx_state.map(PersistedTransactionState::vm_state);
    let ledger_state = stored_state.and_then(VmState::final_name);
    let invalid_ledger = stored_state.is_some_and(|state| {
        !state.is_final()
            && (state != VmState::NONE
                || system
                    .settings()
                    .is_hardfork_enabled(Hardfork::HfHuyao, block_index))
    });
    let (vmstate, evidence) = match (ledger_state, log_state) {
        _ if invalid_ledger => (None, "invalid_ledger"),
        (_, None) if log.is_some() => (ledger_state, "ambiguous_log"),
        (Some(a), Some(b)) if a != b => (ledger_state, "conflict"),
        (Some(_), Some(_)) => (ledger_state, "consistent"),
        (Some(_), None) => (ledger_state, "ledger_only"),
        (None, Some(_)) => (log_state, "log_only"),
        (None, None) => (None, "unknown"),
    };
    let exception = if vmstate == Some("FAULT") && log_state == vmstate {
        execution
            .and_then(|exec| exec.get("exception")?.as_str())
            .map(str::to_owned)
    } else {
        None
    };

    Ok(TransactionReceipt {
        block_index,
        block_hash,
        block_time,
        confirmations,
        state_root_validated,
        compact_history,
        vmstate,
        execution_evidence: evidence,
        exception,
        transaction: confirmation
            .state
            .map(PersistedTransactionState::into_transaction),
    })
}
