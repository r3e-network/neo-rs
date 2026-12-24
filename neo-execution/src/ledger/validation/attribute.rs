use crate::helper::Helper;
use crate::{LedgerContract, NativeHelpers, oracle_contract::OracleContract};
use neo_primitives::UInt160;
use neo_protocol::payloads::{OracleResponse, Transaction, TransactionAttribute, get_fixed_script};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use tracing::warn;

/// Verifies a transaction attribute against protocol settings, chain state, and the owning transaction
/// using the current snapshot index.
pub fn verify_attribute(
    attribute: &TransactionAttribute,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    transaction: &Transaction,
) -> bool {
    let Ok(current_height) = LedgerContract::new().current_index(snapshot) else {
        return false;
    };
    verify_attribute_at_height(attribute, settings, snapshot, transaction, current_height)
}

/// Verifies a transaction attribute at an explicit candidate `height`.
pub fn verify_attribute_at_height(
    attribute: &TransactionAttribute,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    transaction: &Transaction,
    height: u32,
) -> bool {
    match attribute {
        TransactionAttribute::HighPriority => {
            if settings.standby_committee.is_empty() {
                return false;
            }
            let address = NativeHelpers::committee_address(settings, Some(snapshot));
            transaction
                .signers()
                .iter()
                .any(|signer| signer.account == address)
        }
        TransactionAttribute::Conflicts(attribute) => {
            // C# `Conflicts.Verify`: reject when duplicate `Conflicts` attributes share a hash.
            // Most transactions carry 1–2 `Conflicts` entries; avoid allocating a `HashSet` unless needed.
            let mut seen_count = 0usize;
            for (idx, attr) in transaction.attributes().iter().enumerate() {
                if let TransactionAttribute::Conflicts(conflict) = attr {
                    seen_count += 1;
                    if seen_count > 16 {
                        let mut seen_hashes = std::collections::HashSet::with_capacity(seen_count);
                        for other in transaction.attributes() {
                            if let TransactionAttribute::Conflicts(c) = other
                                && !seen_hashes.insert(c.hash)
                            {
                                return false;
                            }
                        }
                        break;
                    }
                    if transaction.attributes()[..idx].iter().any(|prev| {
                        matches!(prev, TransactionAttribute::Conflicts(c) if c.hash == conflict.hash)
                    }) {
                        return false;
                    }
                }
            }
            match LedgerContract::new().contains_transaction(snapshot, &attribute.hash) {
                Ok(exists) => !exists,
                Err(err) => {
                    warn!(target: "neo", hash = %attribute.hash, error = %err, "failed to verify conflicts attribute against ledger");
                    false
                }
            }
        }
        TransactionAttribute::NotValidBefore(attribute) => height >= attribute.height,
        TransactionAttribute::NotaryAssisted(_) => {
            static NOTARY_HASH: std::sync::LazyLock<UInt160> = std::sync::LazyLock::new(|| {
                Helper::get_contract_hash(&UInt160::zero(), 0, "Notary")
            });
            let notary_hash = *NOTARY_HASH;
            let Some(_payer) = transaction
                .signers()
                .iter()
                .find(|signer| signer.account == notary_hash)
            else {
                return false;
            };
            transaction.sender() != Some(notary_hash) || transaction.signers().len() == 2
        }
        TransactionAttribute::OracleResponse(attribute) => {
            verify_oracle_response(attribute, snapshot, transaction)
        }
    }
}

/// Delegates to the canonical attribute-fee policy in `neo-native-contracts`.
///
/// Fee estimation and validation must agree on what an attribute costs, so the
/// scaling rules live with the `PolicyContract` owner and this entry point only
/// forwards to them.
pub fn attribute_network_fee(
    attribute: &TransactionAttribute,
    snapshot: &PersistenceDataCache,
    transaction: &Transaction,
) -> i64 {
    crate::attribute_network_fee(attribute, snapshot, transaction)
}

/// Returns the fixed script required by oracle response transactions.
///
/// Compatibility re-export of the single source of truth in
/// `neo_protocol::payloads::get_fixed_script`; oracle response verification
/// and every response-transaction producer share those exact bytes.
pub fn oracle_fixed_script() -> Vec<u8> {
    get_fixed_script()
}

/// Delegates to the canonical oracle-response verifier in `neo-native-contracts`.
///
/// The `Oracle.verify` native method and ledger attribute validation must accept
/// exactly the same responses, so the algorithm has a single owner
/// (`OracleContract::verify_oracle_response`) and this entry point only forwards
/// to it.
fn verify_oracle_response(
    attribute: &OracleResponse,
    snapshot: &PersistenceDataCache,
    transaction: &Transaction,
) -> bool {
    OracleContract::verify_oracle_response(attribute, snapshot, transaction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::{UInt256, WitnessScope};
    use neo_protocol::payloads::{Conflicts, Signer, Witness};

    #[test]
    fn duplicate_conflicts_attribute_hashes_are_rejected() {
        let settings = ProtocolSettings::default();
        let snapshot = PersistenceDataCache::new(false);
        let dup_hash = UInt256::from([0x11; 32]);
        let distinct_hash = UInt256::from([0x22; 32]);

        let mut dup_tx = Transaction::new();
        dup_tx.set_signers(vec![Signer::new(
            UInt160::zero(),
            WitnessScope::CALLED_BY_ENTRY,
        )]);
        dup_tx.set_attributes(vec![
            TransactionAttribute::Conflicts(Conflicts { hash: dup_hash }),
            TransactionAttribute::Conflicts(Conflicts { hash: dup_hash }),
            TransactionAttribute::Conflicts(Conflicts {
                hash: distinct_hash,
            }),
        ]);
        dup_tx.set_script(vec![0x40]);
        dup_tx.set_witnesses(vec![Witness::empty()]);

        for attr in dup_tx.attributes() {
            assert!(
                !verify_attribute(attr, &settings, &snapshot, &dup_tx),
                "duplicate Conflicts hash must cause Conflicts verification to fail for all Conflicts attributes"
            );
        }

        let mut ok_tx = Transaction::new();
        ok_tx.set_signers(vec![Signer::new(
            UInt160::zero(),
            WitnessScope::CALLED_BY_ENTRY,
        )]);
        ok_tx.set_attributes(vec![
            TransactionAttribute::Conflicts(Conflicts { hash: dup_hash }),
            TransactionAttribute::Conflicts(Conflicts {
                hash: distinct_hash,
            }),
        ]);
        ok_tx.set_script(vec![0x40]);
        ok_tx.set_witnesses(vec![Witness::empty()]);

        for attr in ok_tx.attributes() {
            assert!(
                verify_attribute(attr, &settings, &snapshot, &ok_tx),
                "distinct Conflicts hashes should pass verification"
            );
        }
    }

    #[test]
    fn notary_assisted_attribute_allows_non_none_notary_scope_to_reach_witness_verify() {
        use neo_protocol::payloads::NotaryAssisted;
        let settings = ProtocolSettings::default();
        let snapshot = PersistenceDataCache::new(false);
        let notary_hash = Helper::get_contract_hash(&UInt160::zero(), 0, "Notary");
        let payer_hash = UInt160::from([0x33; 20]);

        let mut tx = Transaction::new();
        tx.set_signers(vec![
            Signer::new(notary_hash, WitnessScope::CALLED_BY_ENTRY),
            Signer::new(payer_hash, WitnessScope::CALLED_BY_ENTRY),
        ]);
        tx.set_attributes(vec![TransactionAttribute::NotaryAssisted(NotaryAssisted {
            nkeys: 1,
        })]);
        tx.set_script(vec![0x40]);
        tx.set_witnesses(vec![Witness::empty(), Witness::empty()]);

        assert!(
            verify_attribute(&tx.attributes()[0], &settings, &snapshot, &tx),
            "NotaryAssisted.Verify defers Notary WitnessScope check to Notary.Verify"
        );
    }
}
