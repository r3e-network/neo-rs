//! Pure-memory stateless execution witness verification (`zkNeo` / stateless full-node foundation).
//!
//! Authenticates a bounded bundle of contract storage proofs strictly against a
//! trusted `pre_state_root` with **zero** disk, network, or `Store` access,
//! hydrating an in-memory map ready for pure-function block verification or
//! future RISC-V zkVM integration.

use crate::state_service::proofs::StateProofError;
use neo_cryptography::mpt_trie::StateProof;
use neo_primitives::UInt256;
use std::collections::BTreeMap;

/// Hard upper bound on storage proof entries admitted in one [`ExecutionWitness`].
pub const MAX_WITNESS_ENTRIES: usize = 16_384;

/// Hard upper bound on encoded proof bytes for a single witness entry (1 MiB).
pub const MAX_WITNESS_PROOF_BYTES: usize = 1024 * 1024;

/// One authenticated storage inclusion proof carried in an [`ExecutionWitness`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WitnessProofEntry {
    /// Raw encoded Neo `StateProof` wire bytes (as emitted by `getproof`).
    pub proof_bytes: Vec<u8>,
}

/// Self-contained stateless witness anchored to a single `pre_state_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionWitness {
    /// Trusted pre-execution state root hash.
    pub pre_state_root: UInt256,
    /// Storage proofs covering keys accessed by the witnessed block.
    pub entries: Vec<WitnessProofEntry>,
}

/// Verified pre-state snapshot hydrated exclusively from an [`ExecutionWitness`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydratedStatelessState {
    /// Root hash every entry in `entries` was cryptographically proven against.
    pub pre_state_root: UInt256,
    /// Map from proven raw storage key (`contract_id_le || suffix`) to value bytes.
    pub entries: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// Builds a self-contained [`ExecutionWitness`] from a canonical `StoreCache`
/// for the requested `(script_hash, key)` set anchored at `pre_state_root`.
pub fn build_execution_witness(
    store_cache: &neo_storage::persistence::StoreCache,
    pre_state_root: UInt256,
    queries: &[(neo_primitives::UInt160, Vec<u8>)],
    tip_root: Option<UInt256>,
    undo_ring: Option<&crate::state_service::undo_ring::StateUndoRing>,
) -> Result<ExecutionWitness, StateProofError> {
    if queries.len() > MAX_WITNESS_ENTRIES {
        return Err(StateProofError::MalformedProof);
    }
    let mut entries = Vec::with_capacity(queries.len());
    for (script_hash, key) in queries {
        let proof_bytes = crate::state_service::proofs::get_proof_with_undo(
            store_cache,
            pre_state_root,
            script_hash,
            key,
            tip_root,
            undo_ring,
        )?;
        entries.push(WitnessProofEntry { proof_bytes });
    }
    Ok(ExecutionWitness {
        pre_state_root,
        entries,
    })
}

/// Verifies every proof in `witness` against `witness.pre_state_root` without
/// touching disk or any backing store, returning the authenticated pre-state map.
///
/// Fails closed on oversized witness bundles, malformed proof frames, forged
/// roots, or conflicting duplicate keys.
pub fn verify_and_hydrate_witness(
    witness: &ExecutionWitness,
) -> Result<HydratedStatelessState, StateProofError> {
    if witness.entries.len() > MAX_WITNESS_ENTRIES {
        return Err(StateProofError::MalformedProof);
    }
    let mut entries = BTreeMap::new();
    for item in &witness.entries {
        if item.proof_bytes.len() > MAX_WITNESS_PROOF_BYTES {
            return Err(StateProofError::MalformedProof);
        }
        let decoded =
            StateProof::decode(&item.proof_bytes).map_err(|_| StateProofError::MalformedProof)?;
        let value = decoded
            .verify(witness.pre_state_root)
            .map_err(|_| StateProofError::InvalidProof)?;
        let key = decoded.key;
        if let Some(existing) = entries.get(&key) {
            if existing != &value {
                return Err(StateProofError::InvalidProof);
            }
            continue;
        }
        entries.insert(key, value);
    }
    Ok(HydratedStatelessState {
        pre_state_root: witness.pre_state_root,
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::mpt_trie::{MemorySnapshot, Trie};
    use neo_storage::types::StorageKey;
    use std::sync::Arc;

    #[test]
    fn stateless_witness_hydrates_authentic_state_and_rejects_forged_root() {
        let mut trie = Trie::new(Arc::new(MemorySnapshot::new()), None, false);

        let k1 = StorageKey::new(7, vec![0x20, 0x01]).to_array();
        let k2 = StorageKey::new(7, vec![0x20, 0x02]).to_array();
        trie.put(&k1, b"alpha").expect("put k1");
        trie.put(&k2, b"beta").expect("put k2");
        trie.commit().expect("commit");
        let root = trie.root_hash().expect("root");

        let p1 = StateProof::new(
            k1.clone(),
            trie.try_get_proof(&k1)
                .expect("p1")
                .expect("some p1")
                .into_iter()
                .collect(),
        )
        .expect("proof 1")
        .encode();
        let p2 = StateProof::new(
            k2.clone(),
            trie.try_get_proof(&k2)
                .expect("p2")
                .expect("some p2")
                .into_iter()
                .collect(),
        )
        .expect("proof 2")
        .encode();

        // Pure-memory hydration without any Store handle.
        let witness = ExecutionWitness {
            pre_state_root: root,
            entries: vec![
                WitnessProofEntry {
                    proof_bytes: p1.clone(),
                },
                WitnessProofEntry { proof_bytes: p2 },
            ],
        };
        let hydrated = verify_and_hydrate_witness(&witness).expect("hydrate valid witness");
        assert_eq!(hydrated.pre_state_root, root);
        assert_eq!(
            hydrated.entries.get(&k1).map(Vec::as_slice),
            Some(b"alpha".as_slice())
        );
        assert_eq!(
            hydrated.entries.get(&k2).map(Vec::as_slice),
            Some(b"beta".as_slice())
        );

        // Forged root must fail closed.
        let mut bad_arr = [0u8; 32];
        bad_arr.copy_from_slice(root.as_ref());
        bad_arr[0] ^= 0x01;
        let forged = ExecutionWitness {
            pre_state_root: UInt256::from(bad_arr),
            entries: vec![WitnessProofEntry { proof_bytes: p1 }],
        };
        assert_eq!(
            verify_and_hydrate_witness(&forged),
            Err(StateProofError::InvalidProof)
        );
    }
}
