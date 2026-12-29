//! Transaction router implementation.
//!
//! Distributed from `neo-core::ledger::transaction_router`. Provides the
//! `TransactionRouter` functionality matching C# Neo `TransactionRouter`.
//!
//! # Dependency adaptation
//!
//! The neo-core original used the `TransactionExt::verify_state_independent`
//! method. That extension trait lives in neo-core; the underlying logic is
//! exposed by `neo_execution::ledger::validation::verify_transaction_state_independent`,
//! which this crate already consumes for its mempool validation path.

use neo_execution::ledger::validation::verify_transaction_state_independent_classified_inline;
use neo_execution::ledger::{PreverifyCompleted, SnapshotValidationCache};
use neo_primitives::{UInt256, VerifyResult};
use neo_protocol::payloads::Transaction;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use rayon::prelude::*;

/// Below this size, serial verification avoids parallel scheduling overhead.
const PARALLEL_PREVERIFY_THRESHOLD: usize = 4;

/// Transaction router for handling transaction pre-verification
#[derive(Debug, Clone)]
pub struct TransactionRouter {
    settings: ProtocolSettings,
}

impl TransactionRouter {
    /// Constructor from protocol settings
    pub fn new(settings: ProtocolSettings) -> Self {
        Self { settings }
    }

    /// Runs state-independent transaction verification before blockchain validation.
    pub fn preverify(&self, transaction: Transaction, relay: bool) -> PreverifyCompleted {
        let (mut result, classified_witnesses) =
            match verify_transaction_state_independent_classified_inline(
                &transaction,
                &self.settings,
            ) {
                Ok(classified) => (VerifyResult::Succeed, Some(classified)),
                Err(err) => (err, None),
            };
        let hash = match transaction.try_hash() {
            Ok(hash) => hash,
            Err(_) => {
                if result == VerifyResult::Succeed {
                    result = VerifyResult::Invalid;
                }
                UInt256::zero()
            }
        };

        PreverifyCompleted {
            hash,
            transaction,
            relay,
            result,
            classified_witnesses,
            precheck_height: None,
        }
    }

    /// Runs cheap state-dependent prechecks against `snapshot` before invoking
    /// state-independent ECDSA verification on surviving transactions.
    pub fn preverify_batch_with_snapshot(
        &self,
        transactions: Vec<(Transaction, bool)>,
        snapshot: &PersistenceDataCache,
    ) -> Vec<PreverifyCompleted> {
        let Ok(mut cache) = SnapshotValidationCache::try_new(snapshot, &self.settings) else {
            return self.preverify_batch(transactions);
        };
        let total = transactions.len();
        let mut results: Vec<Option<PreverifyCompleted>> = vec![None; total];
        let mut survivors = Vec::with_capacity(total);
        let mut survivor_slots = Vec::with_capacity(total);
        for (slot, (tx, relay)) in transactions.into_iter().enumerate() {
            let precheck = cache.verify_state_dependent_precheck(&tx, &self.settings, snapshot);
            if precheck == VerifyResult::Succeed {
                survivors.push((tx, relay));
                survivor_slots.push(slot);
            } else {
                let (hash, result, precheck_height) = match tx.try_hash() {
                    Ok(hash) => (hash, precheck, Some(cache.height())),
                    Err(_) => (UInt256::zero(), VerifyResult::Invalid, None),
                };
                results[slot] = Some(PreverifyCompleted {
                    hash,
                    result,
                    transaction: tx,
                    relay,
                    classified_witnesses: None,
                    precheck_height,
                });
            }
        }
        if !survivors.is_empty() {
            let verified = self.preverify_batch(survivors);
            for (slot, completed) in survivor_slots.into_iter().zip(verified) {
                results[slot] = Some(completed);
            }
        }
        results.into_iter().flatten().collect()
    }

    /// Preverifies a bounded batch using parallel workers for CPU-bound script and
    /// signature checks. Indexed collection preserves input order and each result is
    /// computed from exactly the same inputs as [`Self::preverify`].
    ///
    /// This performs no state-dependent validation or mempool mutation. Callers must
    /// still admit the returned transactions sequentially so conflicts, sender limits,
    /// fee priority and verification-context updates retain their canonical semantics.
    pub fn preverify_batch(
        &self,
        transactions: Vec<(Transaction, bool)>,
    ) -> Vec<PreverifyCompleted> {
        if transactions.len() < PARALLEL_PREVERIFY_THRESHOLD {
            return transactions
                .into_iter()
                .map(|(transaction, relay)| self.preverify(transaction, relay))
                .collect();
        }

        transactions
            .into_par_iter()
            .map(|(transaction, relay)| self.preverify(transaction, relay))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_vm::OpCode;

    #[test]
    fn batch_preverify_matches_serial_results_and_order() {
        let router = TransactionRouter::new(ProtocolSettings::default());
        let transactions = (0..17)
            .map(|nonce| {
                let mut transaction = Transaction::new();
                transaction.set_nonce(nonce);
                transaction.set_script(vec![OpCode::PUSH1.byte()]);
                (transaction, nonce % 2 == 0)
            })
            .collect::<Vec<_>>();
        let expected = transactions
            .iter()
            .cloned()
            .map(|(transaction, relay)| router.preverify(transaction, relay))
            .collect::<Vec<_>>();

        let actual = router.preverify_batch(transactions);

        assert_eq!(actual.len(), expected.len());
        for (index, (actual, expected)) in actual.iter().zip(expected.iter()).enumerate() {
            assert_eq!(actual.transaction.nonce(), index as u32);
            assert_eq!(actual.transaction.nonce(), expected.transaction.nonce());
            assert_eq!(actual.relay, expected.relay);
            assert_eq!(actual.result, expected.result);
        }
    }

    #[test]
    fn preverify_does_not_panic_on_unhashable_oversized_script() {
        let router = TransactionRouter::new(ProtocolSettings::default());
        let mut tx = Transaction::new();
        tx.set_script(vec![OpCode::RET.byte(); u16::MAX as usize + 1]);
        let completed = router.preverify(tx, true);
        assert_ne!(completed.result, VerifyResult::Succeed);
    }

    #[test]
    fn test_precheck_skips_ecdsa() {
        use neo_execution::native_contract::NativeContract;
        use neo_execution::policy_contract::PolicyContract;
        use neo_primitives::{UInt160, WitnessScope};
        use neo_protocol::payloads::{Signer, Witness};
        use neo_storage::{StorageItem, StorageKey};

        let settings = ProtocolSettings::default();
        let router = TransactionRouter::new(settings.clone());
        let snapshot = PersistenceDataCache::new(false);
        let blocked = UInt160::from([0x22; 20]);
        let blocked_key = StorageKey::create_with_uint160(PolicyContract::new().id(), 15, &blocked);
        snapshot.add(blocked_key, StorageItem::from_bytes(Vec::new()));

        let make_tx = |nonce: u32, valid_until: u32, fee: i64, signer: UInt160| {
            let mut tx = Transaction::new();
            tx.set_nonce(nonce);
            tx.set_valid_until_block(valid_until);
            tx.set_network_fee(fee);
            tx.set_script(vec![OpCode::PUSH1.byte()]);
            tx.set_signers(vec![Signer::new(signer, WitnessScope::NONE)]);
            tx.set_witnesses(vec![Witness::new_with_scripts(
                vec![0x01],
                vec![OpCode::PUSH1.byte()],
            )]);
            tx
        };

        // Invalid signature script would fail ECDSA, but precheck rejects earlier.
        let batch = vec![
            (make_tx(1, 0, 100_000_000, UInt160::from([1; 20])), true),
            (
                make_tx(2, 100_000, 100_000_000, UInt160::from([1; 20])),
                true,
            ),
            (make_tx(3, 42, 0, UInt160::from([1; 20])), true),
            (make_tx(4, 42, 100_000_000, blocked), true),
            (make_tx(5, 42, 100_000_000, UInt160::from([3; 20])), false),
        ];

        let out = router.preverify_batch_with_snapshot(batch, &snapshot);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0].result, VerifyResult::Expired);
        assert!(out[0].classified_witnesses.is_none());
        assert_eq!(out[1].result, VerifyResult::NotYetValid);
        assert!(out[1].classified_witnesses.is_none());
        assert_eq!(out[2].result, VerifyResult::InsufficientFunds);
        assert!(out[2].classified_witnesses.is_none());
        assert_eq!(out[3].result, VerifyResult::PolicyFail);
        assert!(out[3].classified_witnesses.is_none());
        assert_eq!(out[4].result, VerifyResult::Succeed);
        assert!(out[4].classified_witnesses.is_some());
    }
}
