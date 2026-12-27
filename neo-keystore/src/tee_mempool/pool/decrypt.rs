use super::*;
use neo_cryptography::Hex;

type Resolution = ([u8; 32], u64, TeeResult<Vec<u8>>);

impl TeeMempool {
    /// Phase A decrypt stage: resolve every `Encrypted` entry through the
    /// fail-closed [`ContentState`] state machine.
    ///
    /// * `Encrypted -> Resolved`: envelope decodes, the KEM decapsulates the
    ///   data key, and the payload AEAD tag verifies. For the
    ///   [`FairOrderingPolicy::ThresholdEncryption`] policy the definitive
    ///   post-decryption ordering key is assigned here, replacing the
    ///   pre-decryption provisional key, so ordering happens strictly after
    ///   decryption.
    /// * `Encrypted -> Rejected`: any envelope/KEM/AEAD (or rollback-floor)
    ///   failure marks the entry `Rejected` and removes it from the ordering
    ///   index. Rejected entries never enter candidate sets; the call never
    ///   panics and returns a per-pass summary.
    ///
    /// In plaintext mode this is a no-op returning an empty summary.
    pub fn resolve_pending(&self) -> ResolveSummary {
        let Some(encryption) = &self.content_encryption else {
            return ResolveSummary::default();
        };
        self.resolve_pending_with_kem(&encryption.kem)
    }

    /// Resolve every `Encrypted` entry using an explicit [`KeyEncapsulation`]
    /// (e.g., a post-quantum [`crate::tee_mempool::MlKem768KemKey`]).
    ///
    /// In plaintext mode this is a no-op returning an empty summary.
    pub fn resolve_pending_with_kem(&self, kem: &KeyEncapsulation) -> ResolveSummary {
        if self.content_encryption.is_none() {
            return ResolveSummary::default();
        }

        self.apply_resolutions(self.pending_resolutions(kem))
    }

    fn pending_resolutions(&self, kem: &KeyEncapsulation) -> Vec<Resolution> {
        // Snapshot encrypted ciphertexts under a short read lock so decryption / KEM
        // opening never stalls mempool writers under global write locks.
        let pending: Vec<_> = {
            let transactions = self.transactions.read();
            transactions
                .iter()
                .filter(|(_, entry)| entry.content_state == ContentState::Encrypted)
                .map(|(hash, entry)| (*hash, entry.timing.sequence_number, entry.data.clone()))
                .collect()
        };

        pending
            .into_iter()
            .map(|(hash, sequence, data)| {
                let res = MempoolCiphertext::decode(&data).and_then(|ciphertext| {
                    ContentCipher::open(&ciphertext, &hash, kem).map(|plaintext| plaintext.to_vec())
                });
                (hash, sequence, res)
            })
            .collect()
    }

    fn apply_resolutions(&self, outcomes: Vec<Resolution>) -> ResolveSummary {
        let mut transactions = self.transactions.write();
        let mut ordered = self.ordered.write();
        let mut summary = ResolveSummary::default();

        for (hash, sequence, outcome) in outcomes {
            let Some(entry) = transactions.get_mut(&hash) else {
                continue;
            };
            // A resubmission with different witnesses can share the unsigned
            // transaction hash. Only resolve the entry from this snapshot.
            if entry.timing.sequence_number != sequence
                || entry.content_state != ContentState::Encrypted
            {
                continue;
            }

            match outcome {
                Ok(plaintext) => {
                    if matches!(
                        self.config.ordering_policy,
                        FairOrderingPolicy::ThresholdEncryption
                    ) {
                        // Threshold-encryption policy: assign the real
                        // ordering key only now that the content is decrypted.
                        let intake_key = std::mem::replace(
                            &mut entry.ordering_key,
                            compute_threshold_decrypted_ordering_key(&entry.timing, &entry.hash),
                        );
                        ordered.remove(&intake_key);
                        ordered.insert(entry.ordering_key.clone(), entry.hash);
                    }
                    entry.resolved_data = Some(plaintext);
                    entry.content_state = ContentState::Resolved;
                    summary.resolved += 1;
                }
                Err(error) => {
                    warn!(
                        tx_hash = %Hex::encode(entry.hash),
                        error = %error,
                        "mempool content decryption failed; rejecting entry (fail-closed)"
                    );
                    ordered.remove(&entry.ordering_key);
                    entry.resolved_data = None;
                    entry.content_state = ContentState::Rejected {
                        reason: error.to_string(),
                    };
                    summary.rejected += 1;
                }
            }
        }

        if summary.resolved + summary.rejected > 0 {
            debug!(
                resolved = summary.resolved,
                rejected = summary.rejected,
                "mempool decrypt stage completed"
            );
        }

        summary
    }

    /// Content state of a pool entry (encrypted-mempool state machine).
    pub fn content_state(&self, tx_hash: &[u8; 32]) -> Option<ContentState> {
        self.transactions
            .read()
            .get(tx_hash)
            .map(|e| e.content_state.clone())
    }

    /// Decrypted payload of an entry, available only once `Resolved`.
    ///
    /// Returns `None` for `Encrypted` and `Rejected` entries (fail-closed).
    /// In plaintext mode the stored bytes ARE the resolved payload.
    pub fn get_resolved_transaction(&self, tx_hash: &[u8; 32]) -> Option<Vec<u8>> {
        let transactions = self.transactions.read();
        self.resolved_bytes(transactions.get(tx_hash)?)
            .map(<[u8]>::to_vec)
    }

    pub(super) fn resolved_bytes<'a>(&self, entry: &'a TeeMempoolEntry) -> Option<&'a [u8]> {
        if entry.content_state != ContentState::Resolved {
            return None;
        }
        match (&entry.resolved_data, self.content_encryption.is_none()) {
            (Some(data), _) => Some(data.as_slice()),
            (None, true) => Some(entry.data.as_slice()),
            (None, false) => None,
        }
    }

    /// Hashes of all `Rejected` entries (decryption/decapsulation failed).
    pub fn rejected_hashes(&self) -> Vec<[u8; 32]> {
        self.transactions
            .read()
            .iter()
            .filter(|(_, entry)| matches!(entry.content_state, ContentState::Rejected { .. }))
            .map(|(hash, _)| *hash)
            .collect()
    }

    /// Drop all `Rejected` entries from the pool, returning how many were
    /// purged. Plain entries are never affected.
    pub fn purge_rejected(&self) -> usize {
        let mut transactions = self.transactions.write();
        let mut ordered = self.ordered.write();

        let rejected: Vec<[u8; 32]> = transactions
            .iter()
            .filter(|(_, entry)| matches!(entry.content_state, ContentState::Rejected { .. }))
            .map(|(hash, _)| *hash)
            .collect();

        let mut fee_tracker = self.fee_tracker.write();
        for hash in &rejected {
            if let Some(entry) = transactions.remove(hash) {
                ordered.remove(&entry.ordering_key);
                fee_tracker.remove(entry.network_fee);
            }
        }

        rejected.len()
    }
}

#[test]
fn late_resolution_does_not_replace_a_new_envelope_under_the_same_hash() {
    let dir = tempfile::tempdir().unwrap();
    let enclave = Arc::new(TeeEnclave::new(crate::tee::enclave::EnclaveConfig {
        backend: crate::tee::TeeBackend::Software,
        sealed_data_path: dir.path().to_path_buf(),
        ..Default::default()
    }));
    enclave.initialize().unwrap();
    let pool = TeeMempool::new(
        enclave,
        TeeMempoolConfig {
            encrypt_contents: true,
            ordering_policy: FairOrderingPolicy::ThresholdEncryption,
            ..Default::default()
        },
    )
    .unwrap();
    let hash = [1; 32];
    let first = pool.add_transaction(hash, vec![1], 10, 1, [3; 20]).unwrap();
    let outcomes = pool.pending_resolutions(&pool.content_encryption.as_ref().unwrap().kem);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].2.as_ref().unwrap(), &[1]);

    // Deterministically replace the entry while the resolution lock is released.
    assert!(pool.remove_transaction(&hash));
    let next = pool.add_transaction(hash, vec![2], 10, 1, [3; 20]).unwrap();
    assert_ne!(first, next);
    assert_eq!(pool.apply_resolutions(outcomes), ResolveSummary::default());
    assert_eq!(pool.content_state(&hash), Some(ContentState::Encrypted));
    assert!(pool.get_ordered_transactions(1).is_empty());
    assert_eq!(pool.resolve_pending().resolved, 1);
    assert_eq!(pool.get_ordered_transactions(1), vec![(hash, vec![2])]);
}
