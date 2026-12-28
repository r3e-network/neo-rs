//! Facts about the last completed NCSP import. These records belong to local
//! StateService metadata, never to contract state or a block's StateRoot.
//!
//! All heights and counts describe the checkpoint when it was imported. A
//! later retention change or a live index failure may further limit queries.

use neo_storage::{StorageKey, persistence::StoreCache};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// NCSP metadata shares the non-contract namespace with the traceable floor.
const PREFIX_SNAPSHOT_HISTORY: u8 = 0xf8;

/// Index capabilities at the point where the snapshot was accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotHistory {
    /// On-disk NCSP version.
    pub version: u8,
    /// Neo network magic.
    pub network: u32,
    /// Final imported block height.
    pub height: u32,
    /// Canonical hexadecimal hash at the imported tip.
    pub block_hash: String,
    /// Independently checked hexadecimal root at the same height.
    pub state_root: String,
    /// Earliest retained non-genesis header.
    pub ledger_from: u32,
    /// Compact history can contain inclusion records without complete
    /// transactions, witnesses or execution logs through this height.
    pub compact_through: Option<u32>,
    /// Whether the node keeps historical trie nodes from its starting state.
    pub full_state: bool,
    /// Receipt availability when ApplicationLogs was enabled.
    pub application_logs: Option<LogHistory>,
    /// Balances and transfer tracking selected by the recipient.
    pub tokens_tracker: Option<TokenHistory>,
    /// StateReads settings for the imported chain.
    pub state_reads: Option<ReadHistory>,
    /// Original signed v4 package, including sections this node did not enable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SnapshotSource>,
}

/// Individual v4 plugin sections. Ordering follows NCSP tags 9, 10 and 11.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotIndex {
    /// Block and transaction application receipts.
    ApplicationLogs,
    /// Token balances, transfers and tracking metadata.
    TokensTracker,
    /// Persisted read sets and their completed ranges.
    StateReads,
}

/// Reproducible commitment to the source records, including the section tag
/// and row count. This does not express a verified execution range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotIndexDigest {
    /// Total stored records, including index metadata.
    pub rows: u64,
    /// Lowercase section SHA-256 in the NCSP v4 canonical record order.
    pub sha256: String,
}

impl SnapshotIndexDigest {
    fn is_valid(&self) -> bool {
        self.rows > 0
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }
}

/// Identifies the signed checkpoint. These values do not attest to execution
/// of historical transactions. The source's signature and the state root are
/// checked separately during import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotSource {
    /// Stable over changes to NCSP frame boundaries and compression.
    pub snapshot_id: String,
    /// SHA-256 of the actual package verified with the operator key.
    pub package_sha256: String,
    /// SHA-256 of the raw ML-DSA-65 public key.
    pub operator_key_sha256: String,
    /// Digest of plain contract rows in NCSP order, excluding all indexes.
    pub contract_state_sha256: String,
    /// Number of rows covered by the contract-state digest.
    pub contract_state_rows: u64,
    /// Original nonempty index sections, independent of which services were
    /// restored locally. Older installed v4 checkpoints lack this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexes: Option<BTreeMap<SnapshotIndex, SnapshotIndexDigest>>,
}

/// ApplicationLogs receipts at import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogHistory {
    /// Configured block horizon. None means no configured expiry.
    pub retention_blocks: Option<u32>,
    /// First block of a locally executed tail or a checked receipt range.
    /// None means no such range was established.
    pub verified_from: Option<u32>,
    /// Counts of actual block and transaction receipts in an indexed package.
    pub block_logs: Option<u64>,
    /// Actual transaction receipt count, if known.
    pub transaction_logs: Option<u64>,
}

/// Token standards and history settings active during import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenHistory {
    /// NEP-17 balance tracking.
    pub nep17: bool,
    /// NEP-11 balance tracking.
    pub nep11: bool,
    /// Whether transfer history is indexed.
    pub transfers: bool,
    /// Configured transfer history horizon.
    pub retention_blocks: Option<u32>,
    /// Optional per-account bound on retained transfers.
    pub max_transfers_per_account: Option<u32>,
    /// A balance seed records observed holders. It cannot prove that all
    /// non-native holders or earlier transfers have been enumerated.
    pub seed: Option<TokenSeed>,
}

/// Non-native balance verification at a compact cutoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenSeed {
    /// Cutoff height used to query token contracts.
    pub height: u32,
    /// Candidate holder records supplied to NeoVM.
    pub holder_hints: u64,
    /// NEP-17 balance entries accepted from execution.
    pub nep17_verified: u64,
    /// NEP-11 entries accepted from execution.
    pub nep11_verified: u64,
}

/// Configuration of the optional StateReads index at import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadHistory {
    /// Configured read-set retention window.
    pub retention_blocks: Option<u32>,
    /// Whether read sets survive a restart.
    pub persistent: bool,
    /// Derived from the v4 section's completed ranges. Older imports may
    /// have only settings. This is never a claim supplied by a manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<crate::state_reads::StateReadsSnapshotCoverage>,
}

impl SnapshotHistory {
    /// Storage key outside all contract namespaces.
    #[must_use]
    pub fn key() -> StorageKey {
        StorageKey::create(
            neo_execution::stateless::STATE_ROOT_STORAGE_ID,
            PREFIX_SNAPSHOT_HISTORY,
        )
    }

    /// Check the record against the same ledger view used to serve the query.
    /// Returning an error keeps an inconsistent checkpoint distinct from a
    /// node which has never imported a snapshot.
    pub fn read_bound(cache: &StoreCache, network: u32, tip: u32) -> Result<Option<Self>, String> {
        let Some(history) = Self::read(cache).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        if history.network != network
            || !(2..=4).contains(&history.version)
            || (history.version < 4 && history.source.is_some())
            || history.height > tip
            || !(1..=history.height).contains(&history.ledger_from)
            || (history.version < 4 && history.compact_through.is_none())
            || history
                .compact_through
                .is_some_and(|cutoff| !(history.ledger_from..=history.height).contains(&cutoff))
        {
            return Err("snapshot history is inconsistent with this ledger".into());
        }
        if let Some(indexes) = history.source.as_ref().and_then(|s| s.indexes.as_ref())
            && indexes.values().any(|section| !section.is_valid())
        {
            return Err("invalid source index digest in snapshot history".into());
        }
        let checkpoint = neo_execution::LedgerContract::new()
            .get_block_hash_by_index(cache, history.height)
            .map_err(|e| e.to_string())?;
        if !checkpoint.is_some_and(|hash| hash.to_string() == history.block_hash) {
            return Err("snapshot history checkpoint is absent or on a different chain".into());
        }
        Ok(Some(history))
    }

    /// No record means unknown provenance, including on pre-metadata nodes.
    /// A malformed record must never be interpreted as a full-history import.
    pub fn read(cache: &StoreCache) -> Result<Option<Self>, serde_json::Error> {
        cache
            .get(&Self::key())
            .map(|item| serde_json::from_slice(item.value()))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_index_digest_requires_positive_rows_and_canonical_hex() {
        let valid = |rows, sha256| SnapshotIndexDigest { rows, sha256 }.is_valid();
        for n in [1, u64::MAX] {
            assert!(valid(n, "0a".repeat(32)));
        }
        assert!(!valid(0, "0a".repeat(32)));
        for hash in [
            "0".repeat(63),
            "0".repeat(65),
            "Ab".repeat(32),
            "gg".repeat(32),
            "á".repeat(32),
        ] {
            assert!(!valid(3, hash));
        }
    }
}
