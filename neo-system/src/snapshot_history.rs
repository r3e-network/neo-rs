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

/// A non-contract record held until both the checkpoint and all attached
/// indexes have been verified and flushed. It is never part of a package.
pub const PREFIX_NCSP_IMPORT_IN_PROGRESS: u8 = 0xfd;

/// Read this key before attempting to hydrate a potentially partial ledger.
#[must_use]
pub fn ncsp_import_sentinel_key() -> StorageKey {
    StorageKey::create(
        neo_execution::stateless::STATE_ROOT_STORAGE_ID,
        PREFIX_NCSP_IMPORT_IN_PROGRESS,
    )
}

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
        self.rows > 0 && canonical_digest(&self.sha256)
    }
}

fn canonical_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Authority selected by the receiver to authenticate the imported state root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotRootAuthority {
    /// The receiver required a verified StateValidator witness.
    StateValidator,
    /// The receiver supplied a checkpoint and checked independent RPC origins.
    PinnedCheckpoint,
}

/// Scope accepted for a local snapshot proof. Historical execution is excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotProofScope {
    /// Plain contract rows reconstruct the imported state root.
    ContractStateOnly,
}

/// How the complete contract-state proof was checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotProofMode {
    /// One bounded frame.
    Single,
    /// Every required subtree, followed by root recomposition.
    Shards,
}

/// Receiver's proof summary at import time, separate from signed package data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotProof {
    /// What the proof covers.
    pub scope: SnapshotProofScope,
    /// Whole frame or complete subtree proofs.
    pub mode: SnapshotProofMode,
    /// Approved program key in lowercase hexadecimal with a `0x` prefix.
    pub vkey: String,
    /// Lowercase SHA-256 of the verifier executable.
    pub verifier_sha256: String,
    /// Number of proven contract-state rows across all frames.
    pub proven_rows: u64,
    /// Number of verified subtrees in sharded mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_shards: Option<u64>,
    /// Maximum rows allowed in each subtree frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows_per_shard: Option<u64>,
}

impl SnapshotProof {
    fn covers(&self, rows: u64) -> bool {
        const MAX_ROWS: u64 = 8192;
        const MAX_SHARDS: u64 = 131_072;
        if rows == 0
            || self.proven_rows != rows
            || !self.vkey.strip_prefix("0x").is_some_and(canonical_digest)
            || !canonical_digest(&self.verifier_sha256)
        {
            return false;
        }
        match (self.mode, self.verified_shards, self.rows_per_shard) {
            (SnapshotProofMode::Single, None, None) => rows <= MAX_ROWS,
            (SnapshotProofMode::Shards, Some(count), Some(limit)) => {
                (1..=rows.min(MAX_SHARDS)).contains(&count)
                    && (1..=MAX_ROWS).contains(&limit)
                    && rows <= count * limit
            }
            _ => false,
        }
    }
}

/// Local acceptance evidence for one imported checkpoint. This does not
/// assert current chain readiness or prove transaction logs and transfers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotAssurance {
    /// How the imported root was authenticated.
    pub root_authority: SnapshotRootAuthority,
    /// Whether a StateValidator witness was verified at the checkpoint.
    pub state_validator_witness: bool,
    /// Number of distinct RPC origins counted by the importer.
    pub rpc_origins: u32,
    /// Nonempty source sections matched against approved digests, in tag order.
    pub matched_indexes: Vec<SnapshotIndex>,
    /// Optional proof covering contract state only.
    pub proof: Option<SnapshotProof>,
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
    /// Optional checks recorded by this receiver when applying its import policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assurance: Option<SnapshotAssurance>,
}

impl SnapshotSource {
    /// Check recorded evidence against its own package metadata. Re-reading
    /// this summary does not rerun RPC requests or verify a proof again.
    pub fn validate(&self) -> Result<(), String> {
        if self
            .indexes
            .as_ref()
            .is_some_and(|indexes| indexes.values().any(|s| !s.is_valid()))
        {
            return Err("invalid source index digest in snapshot history".into());
        }
        let Some(checks) = &self.assurance else {
            return Ok(());
        };
        if self.contract_state_rows == 0
            || [
                &self.snapshot_id,
                &self.package_sha256,
                &self.operator_key_sha256,
                &self.contract_state_sha256,
            ]
            .iter()
            .any(|v| !canonical_digest(v))
        {
            return Err("invalid package identity in snapshot history".into());
        }
        let authorized = match checks.root_authority {
            SnapshotRootAuthority::StateValidator => {
                checks.state_validator_witness && checks.rpc_origins >= 1
            }
            SnapshotRootAuthority::PinnedCheckpoint => checks.rpc_origins >= 2,
        };
        if !authorized {
            return Err("insufficient root authority evidence in snapshot history".into());
        }
        if !checks.matched_indexes.is_sorted_by(|a, b| a < b)
            || checks.matched_indexes.iter().any(|name| {
                self.indexes
                    .as_ref()
                    .is_none_or(|indexes| !indexes.contains_key(name))
            })
        {
            return Err("invalid matched source indexes in snapshot history".into());
        }
        if checks
            .proof
            .as_ref()
            .is_some_and(|proof| !proof.covers(self.contract_state_rows))
        {
            return Err("inconsistent contract-state proof in snapshot history".into());
        }
        Ok(())
    }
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
        if let Some(source) = &history.source {
            source.validate()?;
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

    fn source_record() -> serde_json::Value {
        serde_json::json!({
            "snapshot_id":"11".repeat(32), "package_sha256":"22".repeat(32),
            "operator_key_sha256":"33".repeat(32), "contract_state_sha256":"44".repeat(32),
            "contract_state_rows":8192,
            "indexes":{"application_logs":{"rows":1,"sha256":"ab".repeat(32)},
                       "state_reads":{"rows":2,"sha256":"cd".repeat(32)}}
        })
    }

    fn validated(record: &serde_json::Value) -> Option<SnapshotSource> {
        let source: SnapshotSource = serde_json::from_value(record.clone()).ok()?;
        source.validate().ok()?;
        Some(source)
    }

    fn assured_record() -> serde_json::Value {
        let mut record = source_record();
        record["assurance"] = serde_json::json!({
            "root_authority":"state_validator", "state_validator_witness":true,
            "rpc_origins":1, "matched_indexes":["application_logs","state_reads"],
            "proof":{"scope":"contract_state_only", "mode":"single", "proven_rows":8192,
                     "vkey":format!("0x{}", "ab".repeat(32)), "verifier_sha256":"cd".repeat(32)}
        });
        record
    }

    #[test]
    fn snapshot_assurance_roundtrips_without_upgrading_legacy_records() {
        for record in [source_record(), assured_record()] {
            let source = validated(&record).unwrap();
            assert_eq!(serde_json::to_value(source).unwrap(), record);
        }
        let mut record = assured_record();
        record["assurance"]["proof"] = serde_json::Value::Null;
        assert!(validated(&record).is_some());
        for field in [
            "snapshot_id",
            "package_sha256",
            "operator_key_sha256",
            "contract_state_sha256",
        ] {
            let mut invalid = record.clone();
            invalid[field] = "not-a-digest".into();
            assert!(validated(&invalid).is_none());
        }
        for path in ["/assurance", "/assurance/proof"] {
            let mut record = assured_record();
            record.pointer_mut(path).unwrap()["extra"] = true.into();
            assert!(serde_json::from_value::<SnapshotSource>(record).is_err());
        }
    }

    #[test]
    fn snapshot_assurance_needs_the_selected_authority_and_ordered_source_sections() {
        use serde_json::json;
        let mut record = assured_record();
        for (authority, origins, witness, valid) in [
            ("state_validator", 0, true, false),
            ("state_validator", 1, true, true),
            ("state_validator", 2, false, false),
            ("pinned_checkpoint", 1, true, false),
            ("pinned_checkpoint", 2, false, true),
            ("pinned_checkpoint", 2, true, true),
            ("unknown", 3, true, false),
        ] {
            let check = &mut record["assurance"];
            check["root_authority"] = json!(authority);
            check["rpc_origins"] = json!(origins);
            check["state_validator_witness"] = json!(witness);
            assert_eq!(validated(&record).is_some(), valid);
        }
        let mut record = assured_record();
        for indexes in [
            json!(["state_reads", "application_logs"]),
            json!(["state_reads", "state_reads"]),
            json!(["tokens_tracker"]),
            json!(["unknown"]),
        ] {
            record["assurance"]["matched_indexes"] = indexes;
            assert!(validated(&record).is_none());
        }
        record["indexes"] = serde_json::Value::Null;
        record["assurance"]["matched_indexes"] = json!(["application_logs"]);
        assert!(validated(&record).is_none());
        record["assurance"]["matched_indexes"] = json!([]);
        assert!(validated(&record).is_some());
    }

    #[test]
    fn snapshot_assurance_checks_proof_scope_keys_and_exact_row_coverage() {
        use serde_json::json;
        for (field, value) in [
            ("scope", json!("execution")),
            ("mode", json!("native")),
            ("vkey", json!("ab".repeat(32))),
            ("vkey", json!(format!("0x{}", "AB".repeat(32)))),
            ("verifier_sha256", json!("Ab".repeat(32))),
            ("proven_rows", json!(8191)),
            ("verified_shards", json!(1)),
            ("rows_per_shard", json!(8192)),
        ] {
            let mut record = assured_record();
            record["assurance"]["proof"][field] = value;
            assert!(validated(&record).is_none(), "{field}");
        }
        for rows in [0, 8193, u64::MAX] {
            let mut record = assured_record();
            record["contract_state_rows"] = json!(rows);
            record["assurance"]["proof"]["proven_rows"] = json!(rows);
            assert!(validated(&record).is_none());
        }
        for (rows, count, limit, valid) in [
            (1, 1, 1, true),
            (1, 0, 1, false),
            (1, 2, 1, false),
            (1, 1, 0, false),
            (8193, 1, 8192, false),
            (8193, 2, 8192, true),
            (8193, 1, 8193, false),
            (131072, 131072, 1, true),
            (131073, 131073, 1, false),
            (u64::MAX, u64::MAX, u64::MAX, false),
        ] {
            let mut record = assured_record();
            record["contract_state_rows"] = json!(rows);
            let proof = &mut record["assurance"]["proof"];
            proof["mode"] = json!("shards");
            proof["proven_rows"] = json!(rows);
            proof["verified_shards"] = json!(count);
            proof["rows_per_shard"] = json!(limit);
            assert_eq!(
                validated(&record).is_some(),
                valid,
                "{rows} {count} {limit}"
            );
        }
    }
}
