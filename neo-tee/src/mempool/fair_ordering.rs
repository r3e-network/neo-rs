//! Fair ordering policy for MEV prevention
//!
//! Implements various ordering strategies to prevent front-running and other MEV attacks.

use neo_cryptography::Sha256Hasher;
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

/// Transaction ordering policy
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FairOrderingPolicy {
    /// First-come, first-served based on arrival time in enclave
    /// Most fair but may have lower throughput
    FirstComeFirstServed,

    /// Batch transactions and order randomly within batch
    /// Good balance of fairness and throughput
    BatchedRandom {
        /// Duration to collect transactions before ordering
        batch_interval_ms: u64,
    },

    /// Order by commit timestamp with random tiebreaker
    /// Prevents timestamp manipulation while maintaining order
    CommitReveal {
        /// Duration for commit phase
        commit_duration_ms: u64,
        /// Duration for reveal phase
        reveal_duration_ms: u64,
    },

    /// Threshold encryption - transactions encrypted until block proposal
    /// Strongest MEV protection but highest overhead
    ThresholdEncryption,

    /// Hybrid: FCFS with gas price cap (prevents gas wars)
    FcfsWithGasCap {
        /// Maximum gas price multiplier above median
        max_gas_multiplier: u32,
    },
}

impl Default for FairOrderingPolicy {
    fn default() -> Self {
        // BatchedRandom with 100ms batches is a good default
        FairOrderingPolicy::BatchedRandom {
            batch_interval_ms: 100,
        }
    }
}

/// Information about when a transaction was received
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionTiming {
    /// When the transaction was first seen in the enclave
    pub enclave_arrival_time: SystemTime,
    /// Monotonic sequence number assigned in enclave
    pub sequence_number: u64,
    /// Hash commitment (for commit-reveal scheme)
    pub commitment: Option<[u8; 32]>,
    /// Batch ID this transaction belongs to
    pub batch_id: Option<u64>,
}

impl TransactionTiming {
    pub fn new(sequence_number: u64) -> Self {
        Self {
            enclave_arrival_time: SystemTime::now(),
            sequence_number,
            commitment: None,
            batch_id: None,
        }
    }

    pub fn with_batch(mut self, batch_id: u64) -> Self {
        self.batch_id = Some(batch_id);
        self
    }

    pub fn with_commitment(mut self, commitment: [u8; 32]) -> Self {
        self.commitment = Some(commitment);
        self
    }
}

/// Ordering key for comparing transactions
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderingKey {
    /// Primary sort key (depends on policy)
    pub primary: u64,
    /// Secondary sort key (random tiebreaker)
    pub secondary: u64,
    /// Transaction hash for final tiebreaker
    pub tx_hash: [u8; 32],
}

impl Ord for OrderingKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.primary
            .cmp(&other.primary)
            .then_with(|| self.secondary.cmp(&other.secondary))
            .then_with(|| self.tx_hash.cmp(&other.tx_hash))
    }
}

impl PartialOrd for OrderingKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Compute ordering key based on policy
///
/// `reference_fee` is the median network fee already observed in the pool at
/// intake time (0 when the pool is empty). It anchors the
/// [`FairOrderingPolicy::FcfsWithGasCap`] fee cap: the effective fee used for
/// ordering is `min(network_fee, reference_fee * max_gas_multiplier)`, so a
/// transaction paying above the cap gains no additional ordering advantage
/// while normal fee bidding below the cap is left intact.
pub(super) fn compute_ordering_key(
    policy: FairOrderingPolicy,
    timing: &TransactionTiming,
    tx_hash: &[u8; 32],
    network_fee: i64,
    reference_fee: i64,
) -> OrderingKey {
    match policy {
        FairOrderingPolicy::FirstComeFirstServed => {
            // Primary key is sequence number, secondary is random
            OrderingKey {
                primary: timing.sequence_number,
                secondary: neo_primitives::random::random_u64(),
                tx_hash: *tx_hash,
            }
        }
        FairOrderingPolicy::BatchedRandom { .. } => {
            // Primary key is batch ID, secondary is random within batch
            OrderingKey {
                primary: timing.batch_id.unwrap_or(0),
                secondary: neo_primitives::random::random_u64(),
                tx_hash: *tx_hash,
            }
        }
        FairOrderingPolicy::CommitReveal { .. } => {
            // Primary key is commit time, secondary uses commitment for deterministic ordering
            let commitment_key = timing
                .commitment
                .map_or(0, |c| u64::from_le_bytes(c[..8].try_into().unwrap()));
            OrderingKey {
                primary: timing.sequence_number,
                secondary: commitment_key,
                tx_hash: *tx_hash,
            }
        }
        FairOrderingPolicy::ThresholdEncryption => {
            // PRE-DECRYPTION PROVISIONAL KEY (assigned while the content is
            // still encrypted). For the encrypted mempool (Phase A) the
            // definitive ordering key is only assigned AFTER decryption by the
            // mempool content state machine, via
            // `compute_threshold_decrypted_ordering_key`: ordering is decided
            // at intake (hidden from the host) and revealed once the TEE
            // decrypts the payload. When the policy is used without content
            // encryption this provisional ordering is retained as-is.
            OrderingKey {
                primary: 0,
                secondary: neo_primitives::random::random_u64(),
                tx_hash: *tx_hash,
            }
        }
        FairOrderingPolicy::FcfsWithGasCap { max_gas_multiplier } => {
            // Hybrid fee-priority + FCFS with a fee cap (prevents gas wars):
            // the effective fee is `min(network_fee, reference_fee *
            // max_gas_multiplier)`. Below the cap, a higher fee sorts earlier
            // (smaller key) — normal fee bidding is allowed. At or above the
            // cap, every transaction lands in the same fee tier and gains no
            // further advantage; ordering then falls back to FCFS arrival
            // order (enclave sequence number), which is exactly the
            // anti-gas-war property. The multiplier is floored at 1 so a
            // misconfigured 0 cannot collapse the tiers, and negative
            // effective fees clamp to 0 before the u64 key conversion.
            let multiplier = max_gas_multiplier.max(1) as i64;
            let fee_cap = reference_fee.saturating_mul(multiplier);
            let effective_fee = network_fee.min(fee_cap).max(0) as u64;
            // Invert the fee so a HIGHER effective fee produces a SMALLER
            // key: the ordered index is iterated ascending, so higher-priority
            // transactions must sort first.
            OrderingKey {
                primary: u64::MAX - effective_fee,
                secondary: timing.sequence_number,
                tx_hash: *tx_hash,
            }
        }
    }
}

/// Compute the post-decryption ordering key for the threshold-encryption
/// policy (Privacy Mode Phase A).
///
/// This is the *real* policy key, replacing the pre-decryption provisional key
/// produced by [`compute_ordering_key`]: it is assigned by the mempool content
/// state machine only after a transaction has been successfully decrypted and
/// AEAD-verified (`Encrypted -> Resolved`). Ordering is by enclave arrival
/// sequence (decided at intake, hidden from the host, revealed at decrypt
/// time), with a deterministic domain-separated digest as tiebreaker. The key
/// feeds the same `BTreeMap<OrderingKey, _>` index as every other policy, so
/// `generate_ordering_proof` keeps working unchanged.
pub(super) fn compute_threshold_decrypted_ordering_key(
    timing: &TransactionTiming,
    tx_hash: &[u8; 32],
) -> OrderingKey {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"neo-tee-threshold-ordering-v1");
    hasher.update(timing.sequence_number.to_le_bytes());
    hasher.update(tx_hash);
    let digest = hasher.finalize();

    OrderingKey {
        primary: timing.sequence_number,
        secondary: u64::from_le_bytes(
            digest[..8]
                .try_into()
                .expect("SHA-256 digest always provides 8 bytes"),
        ),
        tx_hash: *tx_hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fcfs_ordering() {
        let policy = FairOrderingPolicy::FirstComeFirstServed;

        let timing1 = TransactionTiming::new(1);
        let timing2 = TransactionTiming::new(2);

        let hash1 = [0u8; 32];
        let hash2 = [1u8; 32];

        let key1 = compute_ordering_key(policy, &timing1, &hash1, 1000, 0);
        let key2 = compute_ordering_key(policy, &timing2, &hash2, 2000, 0);

        // Earlier sequence number should come first
        assert!(key1 < key2);
    }

    #[test]
    fn test_batched_ordering() {
        let policy = FairOrderingPolicy::BatchedRandom {
            batch_interval_ms: 100,
        };

        let timing1 = TransactionTiming::new(1).with_batch(1);
        let timing2 = TransactionTiming::new(2).with_batch(1);
        let timing3 = TransactionTiming::new(3).with_batch(2);

        let hash1 = [0u8; 32];
        let hash2 = [1u8; 32];
        let hash3 = [2u8; 32];

        let key1 = compute_ordering_key(policy, &timing1, &hash1, 1000, 0);
        let key2 = compute_ordering_key(policy, &timing2, &hash2, 1000, 0);
        let key3 = compute_ordering_key(policy, &timing3, &hash3, 1000, 0);

        // Same batch should have same primary key
        assert_eq!(key1.primary, key2.primary);
        // Different batch should have different primary key
        assert!(key1.primary < key3.primary);
    }

    #[test]
    fn test_threshold_decrypted_ordering_preserves_arrival_sequence() {
        let hash1 = [1u8; 32];
        let hash2 = [2u8; 32];
        let hash3 = [3u8; 32];

        let key1 = compute_threshold_decrypted_ordering_key(&TransactionTiming::new(10), &hash1);
        let key2 = compute_threshold_decrypted_ordering_key(&TransactionTiming::new(20), &hash2);
        let key3 = compute_threshold_decrypted_ordering_key(&TransactionTiming::new(30), &hash3);

        // Ordering after decryption follows enclave arrival sequence.
        assert!(key1 < key2);
        assert!(key2 < key3);

        // The key is deterministic (same inputs -> same key), so ordering
        // proofs remain reproducible across repeated resolution.
        let key1_again =
            compute_threshold_decrypted_ordering_key(&TransactionTiming::new(10), &hash1);
        assert_eq!(key1, key1_again);

        // Distinct hashes never collide on the full key.
        assert_ne!(
            key1,
            compute_threshold_decrypted_ordering_key(&TransactionTiming::new(10), &hash2)
        );
    }

    #[test]
    fn test_fcfs_gas_cap_limits_fee_priority_to_multiplier_times_reference() {
        let policy = FairOrderingPolicy::FcfsWithGasCap {
            max_gas_multiplier: 2,
        };
        // Pool reference (median) fee: 100 -> fee cap tier = 200.
        let reference_fee = 100;

        // Below the cap, a higher effective fee sorts earlier (smaller key),
        // even when it arrived later.
        let high_bidder = compute_ordering_key(
            policy,
            &TransactionTiming::new(2),
            &[1u8; 32],
            150,
            reference_fee,
        );
        let low_bidder = compute_ordering_key(
            policy,
            &TransactionTiming::new(1),
            &[2u8; 32],
            100,
            reference_fee,
        );
        assert!(
            high_bidder < low_bidder,
            "below-cap fee bidding must grant priority"
        );

        // At or above the cap every transaction ties on the fee tier: paying
        // 1000 or 5000 lands in the same tier as paying exactly the cap 200.
        let cap_a = compute_ordering_key(
            policy,
            &TransactionTiming::new(5),
            &[1u8; 32],
            1000,
            reference_fee,
        );
        let cap_b = compute_ordering_key(
            policy,
            &TransactionTiming::new(6),
            &[2u8; 32],
            5000,
            reference_fee,
        );
        let at_cap = compute_ordering_key(
            policy,
            &TransactionTiming::new(7),
            &[3u8; 32],
            200,
            reference_fee,
        );
        assert_eq!(cap_a.primary, cap_b.primary);
        assert_eq!(cap_a.primary, at_cap.primary);

        // Above the cap, extra fee spending buys nothing: ties resolve by
        // FCFS arrival order (enclave sequence number).
        assert!(
            cap_a < cap_b,
            "above-cap ties must fall back to FCFS sequence"
        );
    }

    #[test]
    fn test_fcfs_gas_cap_with_empty_pool_reference_degrades_to_pure_fcfs() {
        let policy = FairOrderingPolicy::FcfsWithGasCap {
            max_gas_multiplier: 2,
        };

        // An empty pool provides no reference fee (0), so every effective fee
        // clamps to 0 and ordering is purely by arrival sequence.
        let first = compute_ordering_key(policy, &TransactionTiming::new(1), &[7u8; 32], 12345, 0);
        let second = compute_ordering_key(policy, &TransactionTiming::new(2), &[8u8; 32], 99999, 0);
        assert_eq!(first.primary, second.primary);
        assert!(
            first < second,
            "empty-pool reference must degrade to pure FCFS"
        );

        // Negative fees also clamp to the zero tier instead of wrapping in u64.
        let negative =
            compute_ordering_key(policy, &TransactionTiming::new(1), &[7u8; 32], -5, 100);
        assert_eq!(negative.primary, u64::MAX);
    }
}
