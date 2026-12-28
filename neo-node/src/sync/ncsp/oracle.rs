//! Pending Oracle callbacks can need the original transaction's signers even
//! after it leaves the traceable window. A historical hash cannot supply them.

use anyhow::{Context, Result, ensure};
use neo_execution::{LedgerContract, OracleContract};
use neo_primitives::UInt256;
use neo_protocol::payloads::Block;
use neo_storage::persistence::PersistenceDataCache;
use std::collections::HashSet;

// Several requests, including chained callbacks, can share an original transaction.
fn pending_originals(snapshot: &PersistenceDataCache) -> Result<HashSet<UInt256>> {
    Ok(OracleContract::new()
        .get_requests(snapshot)
        .context("read pending Oracle requests at NCSP cutoff")?
        .into_iter()
        .map(|(_, request)| request.original_tx_id)
        .collect())
}

/// Extend the export window only as far back as a pending request requires.
pub(super) fn required_window_start(
    snapshot: &PersistenceDataCache,
    mut start: u32,
) -> Result<u32> {
    let ledger = LedgerContract::new();
    for hash in pending_originals(snapshot)? {
        let state = ledger
            .get_transaction_state(snapshot, &hash)
            .with_context(|| {
                format!("read original transaction {hash} for pending Oracle request")
            })?
            .with_context(|| {
                format!(
                    "NCSP export needs original transaction {hash} for a pending Oracle request. \
                     Use a source with complete transaction history"
                )
            })?;
        ensure!(
            state.try_transaction_hash()? == hash,
            "NCSP export found a mismatched original transaction for pending Oracle request {hash}"
        );
        // Genesis is always encoded separately from the positive-height window.
        if state.block_index() != 0 {
            start = start.min(state.block_index());
        }
    }
    Ok(start)
}

/// Check the assembled, verified anchor bodies before replacing any local data.
/// Keep only the outstanding request hashes, never a second index of the window.
pub(super) fn verify_original_transactions(
    snapshot: &PersistenceDataCache,
    anchor_blocks: &[(Block, Vec<u8>)],
) -> Result<()> {
    let mut missing = pending_originals(snapshot)?;
    if missing.is_empty() {
        return Ok(());
    }
    for (block, _) in anchor_blocks {
        for tx in &block.transactions {
            missing.remove(&tx.try_hash()?);
            if missing.is_empty() {
                return Ok(());
            }
        }
    }
    anyhow::bail!(
        "NCSP anchor window lacks {} original transaction(s) for pending Oracle requests. \
         Use a snapshot with a longer transaction window or replay the chain",
        missing.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::ncsp::window_codec::{transaction_from_unsigned, unsigned_bytes};
    use neo_execution::{NativeContract, native::oracle_request::OracleRequestStackProjection};
    use neo_primitives::UInt160;
    use neo_protocol::OracleRequest;
    use neo_protocol::payloads::{Signer, Transaction, Witness, WitnessScope};
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{ExecutionEngineLimits, VmState, binary_serializer::BinarySerializer};

    fn request_key(id: u64) -> StorageKey {
        StorageKey::create_with_bytes(OracleContract::new().id(), 0x07, &id.to_be_bytes())
    }

    fn request(snapshot: &PersistenceDataCache, id: u64, hash: UInt256) {
        let request = OracleRequest::new(
            hash,
            10_000_000,
            "https://example.invalid".into(),
            None,
            UInt160::from([1; 20]),
            "callback".into(),
            vec![0],
        );
        let bytes = BinarySerializer::serialize_stack_value(
            &request.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .unwrap();
        snapshot.update(request_key(id), StorageItem::from_bytes(bytes));
    }

    fn transaction(nonce: u32) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_script(vec![0x40]);
        tx.set_signers(vec![Signer::new(
            UInt160::from([1; 20]),
            WitnessScope::NONE,
        )]);
        tx.set_witnesses(vec![Witness::empty()]);
        tx
    }

    fn anchor(snapshot: &PersistenceDataCache, height: u32) -> (Block, Vec<u8>) {
        let tx = transaction(height);
        let hash = tx.hash();
        let (key, value) = LedgerContract::new()
            .encode_transaction_entry(&tx, &hash, height, VmState::HALT)
            .unwrap();
        snapshot.update(key, value);
        let mut block = Block::new();
        block.header.set_index(height);
        block
            .transactions
            .push(transaction_from_unsigned(&unsigned_bytes(&tx).unwrap(), &hash).unwrap());
        (block, vec![VmState::HALT.to_byte()])
    }

    #[test]
    fn only_pending_requests_extend_the_window_and_shared_originals_count_once() {
        let snapshot = PersistenceDataCache::new(false);
        let blocks = [anchor(&snapshot, 2), anchor(&snapshot, 8)];
        assert_eq!(required_window_start(&snapshot, 8).unwrap(), 8);
        verify_original_transactions(&snapshot, &[]).unwrap();

        request(&snapshot, 1, blocks[1].0.transactions[0].hash());
        assert_eq!(required_window_start(&snapshot, 8).unwrap(), 8);
        assert_eq!(required_window_start(&snapshot, 7).unwrap(), 7);
        for id in [2, 3] {
            request(&snapshot, id, blocks[0].0.transactions[0].hash());
        }
        assert_eq!(required_window_start(&snapshot, 8).unwrap(), 2);
        verify_original_transactions(&snapshot, &blocks).unwrap();
        // The source ledger still has both bodies. Only the transmitted anchors count.
        assert!(verify_original_transactions(&snapshot, &blocks[1..]).is_err());
        assert!(verify_original_transactions(&snapshot, &blocks[..1]).is_err());
        snapshot.delete(&request_key(2));
        assert_eq!(required_window_start(&snapshot, 8).unwrap(), 2);
        snapshot.delete(&request_key(3));
        assert_eq!(required_window_start(&snapshot, 8).unwrap(), 8);
        verify_original_transactions(&snapshot, &blocks[1..]).unwrap();
    }

    #[test]
    fn genesis_is_checked_separately_without_extending_the_window() {
        let snapshot = PersistenceDataCache::new(false);
        let blocks = [anchor(&snapshot, 0), anchor(&snapshot, 8)];
        request(&snapshot, 1, blocks[0].0.transactions[0].hash());
        assert_eq!(required_window_start(&snapshot, 8).unwrap(), 8);
        verify_original_transactions(&snapshot, &blocks).unwrap();
        assert!(verify_original_transactions(&snapshot, &blocks[1..]).is_err());
    }

    #[test]
    fn missing_hash_only_and_mismatched_originals_cannot_be_exported() {
        let snapshot = PersistenceDataCache::new(false);
        let hash = transaction(2).hash();
        request(&snapshot, 1, hash);
        assert!(required_window_start(&snapshot, 1).is_err());
        let ledger = LedgerContract::new();
        let (key, value) = ledger.encode_transaction_hash_only_entry(&hash, 2).unwrap();
        snapshot.update(key, value);
        assert!(required_window_start(&snapshot, 8).is_err());
        assert!(verify_original_transactions(&snapshot, &[]).is_err());
        let (key, value) = ledger
            .encode_transaction_entry(&transaction(3), &hash, 2, VmState::HALT)
            .unwrap();
        snapshot.update(key, value);
        assert!(required_window_start(&snapshot, 8).is_err());
    }

    #[test]
    fn malformed_request_is_not_treated_as_an_empty_queue() {
        let snapshot = PersistenceDataCache::new(false);
        snapshot.update(request_key(1), StorageItem::from_bytes(vec![0xff]));
        assert!(required_window_start(&snapshot, 8).is_err());
        assert!(verify_original_transactions(&snapshot, &[]).is_err());
    }
}
