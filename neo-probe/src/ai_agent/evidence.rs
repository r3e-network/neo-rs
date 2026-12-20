use std::collections::{BTreeMap, BTreeSet};

use crate::ai_agent::store_files::hex_sha256;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Current schema version for redacted evidence bundles.
pub const EVIDENCE_SCHEMA_VERSION: u16 = 1;
const REDACTED: &str = "[REDACTED]";

/// Category of diagnostic observation or deterministic finding carried by an [`EvidenceItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// Local chain height and block progression observation.
    ChainProgress,
    /// Consensus view, validator quorum, and stall observation.
    ConsensusState,
    /// Validator participation and liveness observation.
    ValidatorState,
    /// Peer connectivity and peer-height observation.
    PeerState,
    /// Wall-clock timing and stall duration observation.
    Timing,
    /// Fixed deterministic rule finding derived from node observations.
    DetectorFinding,
    /// Deterministic transaction validation outcome in the mempool.
    TransactionValidation,
    /// Block persistence or chain commit state observation.
    ChainCommit,
    /// State root commit observation.
    StateRootCommit,
    /// Signer or consensus key readiness observation.
    SignerState,
    /// Node recovery state observation.
    RecoveryState,
    /// Parent-validated output produced by the restricted probe worker.
    ProbeResult,
    /// Bounded mempool transaction quarantine state observation.
    QuarantineState,
    // Keep new variants at the end to preserve existing binary enum discriminants.
    /// Deterministic transaction execution outcome observed by the node runtime.
    TransactionExecution,
    /// A fixed local rule finding derived from a parent-validated probe result.
    ProbeRuleFinding,
}

/// Subsystem that emitted an [`EvidenceItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    /// Node metrics sampler.
    NodeMetrics,
    /// Consensus snapshot sampler.
    ConsensusSnapshot,
    /// Peer state snapshot sampler.
    PeerSnapshot,
    /// Fixed deterministic rule detector.
    DeterministicDetector,
    /// Core node runtime observer.
    NodeRuntime,
    /// Mempool admission and quarantine policy observer.
    MempoolPolicy,
    /// Isolated restricted probe worker.
    RestrictedProbe,
}

/// Authority assigned by the trusted receiver after validating evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceAuthority {
    /// A read-only observation that cannot authorize an action by itself.
    Observation,
    /// A repeatable deterministic rule produced this record.
    DeterministicRule,
    /// Advisory model output; never sufficient to authorize an action.
    Model,
}

/// Redacted diagnostic evidence item exposed to deterministic rules and advisory models.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceItem {
    /// Unique identifier for this evidence item within a bundle or registry.
    pub id: String,
    /// Category of evidence carried by `fields`.
    pub kind: EvidenceKind,
    /// Subsystem that emitted the evidence.
    pub source: EvidenceSource,
    /// Chain block height observed when the evidence was captured.
    pub observed_height: u32,
    fields: BTreeMap<String, Value>,
}

impl EvidenceItem {
    /// Creates a validated evidence item after recursively redacting sensitive keys.
    pub fn new(
        id: impl Into<String>,
        kind: EvidenceKind,
        source: EvidenceSource,
        observed_height: u32,
        fields: BTreeMap<String, Value>,
    ) -> Result<Self, EvidenceError> {
        let id = id.into();
        if id.is_empty() || id.len() > 128 || !id.chars().all(valid_id_character) {
            return Err(EvidenceError::InvalidId(id));
        }
        let fields = fields
            .into_iter()
            .map(|(key, value)| {
                let sanitized = sanitize_value(Some(&key), value);
                (key, sanitized)
            })
            .collect();
        Ok(Self {
            id,
            kind,
            source,
            observed_height,
            fields,
        })
    }

    /// Returns the sanitized key-value payload of this evidence item.
    #[must_use]
    pub fn fields(&self) -> &BTreeMap<String, Value> {
        &self.fields
    }

    /// Returns the canonical SHA-256 digest of the complete sanitized item.
    pub fn content_hash(&self) -> Result<String, EvidenceError> {
        let encoded = serde_json::to_vec(self).map_err(|_| EvidenceError::Serialization)?;
        Ok(hex_sha256(&encoded))
    }

    /// Returns `true` if any string field in this item exhibits prompt-injection
    /// indicators or carries a non-empty `suspicious_patterns` taint marker.
    #[must_use]
    pub fn contains_prompt_injection(&self) -> bool {
        self.fields
            .values()
            .any(|v| value_contains_prompt_injection(v, 0))
    }
}

fn value_contains_prompt_injection(value: &Value, depth: usize) -> bool {
    if depth >= MAX_SANITIZE_DEPTH {
        return false;
    }
    match value {
        Value::String(s) => crate::ai_agent::taint::contains_prompt_injection_pattern(s),
        Value::Object(map) => {
            if let Some(Value::Array(patterns)) = map.get("suspicious_patterns")
                && !patterns.is_empty()
            {
                return true;
            }
            map.values()
                .any(|v| value_contains_prompt_injection(v, depth + 1))
        }
        Value::Array(values) => values
            .iter()
            .any(|v| value_contains_prompt_injection(v, depth + 1)),
        _ => false,
    }
}

/// Versioned collection of validated, redacted [`EvidenceItem`] entries at a chain tip height.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceBundle {
    /// Evidence bundle schema version.
    pub schema_version: u16,
    /// Unix timestamp in milliseconds when the bundle was captured.
    pub captured_at_unix_ms: u64,
    /// Local chain tip height when the bundle was captured.
    pub tip_height: u32,
    /// Non-empty list of unique evidence items not exceeding `tip_height`.
    pub items: Vec<EvidenceItem>,
}

/// Receiver-validated, hash-addressed evidence used by action authorization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRecord {
    /// Identifier matching `item.id`.
    pub id: String,
    /// Canonical SHA-256 hash covering metadata and the wrapped [`EvidenceItem`].
    pub content_hash: String,
    /// Trust authority assigned by the receiver.
    pub authority: EvidenceAuthority,
    /// Category matching `item.kind`.
    pub kind: EvidenceKind,
    /// Source matching `item.source`.
    pub source: EvidenceSource,
    /// Height matching `item.observed_height`.
    pub observed_height: u32,
    /// Unix timestamp in milliseconds when the evidence was observed.
    pub observed_at_unix_ms: u64,
    /// Optional transaction hash bound to this evidence record.
    pub transaction_hash: Option<String>,
    /// Local chain tip height at the time the record was bound.
    pub tip_height: u32,
    /// Optional block hash of the chain tip at binding time.
    pub tip_hash: Option<String>,
    /// Version of the rule or observer that produced this record.
    pub rule_version: String,
    /// Underlying redacted evidence item.
    pub item: EvidenceItem,
}

impl EvidenceRecord {
    /// Wraps `item` into an integrity-hashed [`EvidenceRecord`] at `item.observed_height`.
    pub fn new(
        item: EvidenceItem,
        authority: EvidenceAuthority,
        observed_at_unix_ms: u64,
        transaction_hash: Option<String>,
        rule_version: impl Into<String>,
    ) -> Result<Self, EvidenceError> {
        let tip_height = item.observed_height;
        Self::new_with_context(
            item,
            authority,
            observed_at_unix_ms,
            transaction_hash,
            tip_height,
            None,
            rule_version,
        )
    }

    /// Wraps `item` into an integrity-hashed [`EvidenceRecord`] with explicit chain tip context.
    pub fn new_with_context(
        item: EvidenceItem,
        authority: EvidenceAuthority,
        observed_at_unix_ms: u64,
        transaction_hash: Option<String>,
        tip_height: u32,
        tip_hash: Option<String>,
        rule_version: impl Into<String>,
    ) -> Result<Self, EvidenceError> {
        Self::new_with_context_inner(
            item,
            authority,
            observed_at_unix_ms,
            transaction_hash,
            tip_height,
            tip_hash,
            rule_version.into(),
            false,
        )
    }

    pub(crate) fn new_validated_probe_result(
        item: EvidenceItem,
        observed_at_unix_ms: u64,
        transaction_hash: Option<String>,
        tip_height: u32,
        tip_hash: Option<String>,
        rule_version: String,
    ) -> Result<Self, EvidenceError> {
        Self::new_with_context_inner(
            item,
            EvidenceAuthority::Observation,
            observed_at_unix_ms,
            transaction_hash,
            tip_height,
            tip_hash,
            rule_version,
            true,
        )
    }

    fn new_with_context_inner(
        item: EvidenceItem,
        authority: EvidenceAuthority,
        observed_at_unix_ms: u64,
        transaction_hash: Option<String>,
        tip_height: u32,
        tip_hash: Option<String>,
        rule_version: String,
        parent_validated_probe: bool,
    ) -> Result<Self, EvidenceError> {
        let is_probe_result = item.kind == EvidenceKind::ProbeResult
            || item.source == EvidenceSource::RestrictedProbe;
        if is_probe_result
            && (item.kind != EvidenceKind::ProbeResult
                || item.source != EvidenceSource::RestrictedProbe
                || authority != EvidenceAuthority::Observation
                || !parent_validated_probe)
        {
            return Err(EvidenceError::InvalidAuthority);
        }
        if observed_at_unix_ms == 0
            || rule_version.trim().is_empty()
            || rule_version.len() > 128
            || transaction_hash
                .as_ref()
                .is_some_and(|hash| hash.is_empty() || hash.len() > 128)
            || tip_hash
                .as_ref()
                .is_some_and(|hash| hash.is_empty() || hash.len() > 128)
            || item.observed_height > tip_height.saturating_add(1)
        {
            return Err(EvidenceError::InvalidRecord);
        }
        let mut record = Self {
            id: item.id.clone(),
            content_hash: String::new(),
            authority,
            kind: item.kind,
            source: item.source,
            observed_height: item.observed_height,
            observed_at_unix_ms,
            transaction_hash,
            tip_height,
            tip_hash,
            rule_version,
            item,
        };
        record.validate_metadata()?;
        record.content_hash = record.calculate_hash()?;
        Ok(record)
    }

    /// Verifies both metadata consistency and the SHA-256 content hash of this record.
    pub fn verify_integrity(&self) -> Result<(), EvidenceError> {
        self.validate_metadata()?;
        self.verify_hash()
    }

    /// Recomputes and verifies `content_hash` against this record's contents.
    pub fn verify_hash(&self) -> Result<(), EvidenceError> {
        if self.content_hash == self.calculate_hash()? {
            Ok(())
        } else {
            Err(EvidenceError::RecordHashMismatch)
        }
    }

    fn validate_metadata(&self) -> Result<(), EvidenceError> {
        if self.id != self.item.id
            || self.kind != self.item.kind
            || self.source != self.item.source
            || self.observed_height != self.item.observed_height
            || self.observed_height > self.tip_height.saturating_add(1)
        {
            return Err(EvidenceError::RecordMetadataMismatch);
        }
        let item_transaction_hash = self
            .item
            .fields()
            .get("transaction_hash")
            .and_then(Value::as_str);
        if self.transaction_hash.as_deref() != item_transaction_hash {
            return Err(EvidenceError::TransactionBindingMismatch);
        }
        if (self.kind == EvidenceKind::ProbeResult)
            != (self.source == EvidenceSource::RestrictedProbe)
            || (self.kind == EvidenceKind::ProbeResult
                && self.authority != EvidenceAuthority::Observation)
        {
            return Err(EvidenceError::InvalidAuthority);
        }
        match self.authority {
            EvidenceAuthority::DeterministicRule => {
                let rule_matches = self
                    .item
                    .fields()
                    .get("rule_version")
                    .and_then(Value::as_str)
                    == Some(self.rule_version.as_str());
                if !matches!(
                    self.kind,
                    EvidenceKind::DetectorFinding | EvidenceKind::ProbeRuleFinding
                ) || self.source != EvidenceSource::DeterministicDetector
                    || !rule_matches
                {
                    return Err(EvidenceError::InvalidAuthority);
                }
            }
            EvidenceAuthority::Observation | EvidenceAuthority::Model => {
                if self.source == EvidenceSource::DeterministicDetector {
                    return Err(EvidenceError::InvalidAuthority);
                }
            }
        }
        Ok(())
    }

    fn calculate_hash(&self) -> Result<String, EvidenceError> {
        #[derive(Serialize)]
        struct HashMaterial<'a> {
            id: &'a str,
            authority: EvidenceAuthority,
            kind: EvidenceKind,
            source: EvidenceSource,
            observed_height: u32,
            observed_at_unix_ms: u64,
            transaction_hash: &'a Option<String>,
            tip_height: u32,
            tip_hash: &'a Option<String>,
            rule_version: &'a str,
            item: &'a EvidenceItem,
        }
        let encoded = serde_json::to_vec(&HashMaterial {
            id: &self.id,
            authority: self.authority,
            kind: self.kind,
            source: self.source,
            observed_height: self.observed_height,
            observed_at_unix_ms: self.observed_at_unix_ms,
            transaction_hash: &self.transaction_hash,
            tip_height: self.tip_height,
            tip_hash: &self.tip_hash,
            rule_version: &self.rule_version,
            item: &self.item,
        })
        .map_err(|_| EvidenceError::Serialization)?;
        Ok(hex_sha256(&encoded))
    }
}

impl EvidenceBundle {
    /// Creates and validates a non-empty evidence bundle at [`EVIDENCE_SCHEMA_VERSION`].
    pub fn new(
        captured_at_unix_ms: u64,
        tip_height: u32,
        items: Vec<EvidenceItem>,
    ) -> Result<Self, EvidenceError> {
        if items.is_empty() {
            return Err(EvidenceError::EmptyBundle);
        }
        let mut ids = BTreeSet::new();
        for item in &items {
            if !ids.insert(item.id.as_str()) {
                return Err(EvidenceError::DuplicateId(item.id.clone()));
            }
            if item.observed_height > tip_height {
                return Err(EvidenceError::FutureHeight {
                    evidence_id: item.id.clone(),
                    observed: item.observed_height,
                    tip: tip_height,
                });
            }
        }
        Ok(Self {
            schema_version: EVIDENCE_SCHEMA_VERSION,
            captured_at_unix_ms,
            tip_height,
            items,
        })
    }

    /// Validates the bundle schema version, non-emptiness, ID uniqueness, and item heights.
    pub fn validate(&self) -> Result<(), EvidenceError> {
        if self.schema_version != EVIDENCE_SCHEMA_VERSION {
            return Err(EvidenceError::UnsupportedVersion(self.schema_version));
        }
        Self::new(
            self.captured_at_unix_ms,
            self.tip_height,
            self.items.clone(),
        )
        .map(|_| ())
    }

    /// Returns `true` if the bundle contains an evidence item with identifier `id`.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.items.iter().any(|item| item.id == id)
    }
}

fn valid_id_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | ':' | '.')
}

const MAX_SANITIZE_DEPTH: usize = 64;

fn sanitize_value(key: Option<&str>, value: Value) -> Value {
    sanitize_value_bounded(key, value, 0)
}

fn sanitize_value_bounded(key: Option<&str>, value: Value, depth: usize) -> Value {
    if key.is_some_and(is_sensitive_key) {
        return Value::String(REDACTED.to_owned());
    }
    if depth >= MAX_SANITIZE_DEPTH {
        return Value::String("[MAX_DEPTH]".to_owned());
    }
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let value = sanitize_value_bounded(Some(&key), value, depth + 1);
                    (key, value)
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| sanitize_value_bounded(None, value, depth + 1))
                .collect(),
        ),
        Value::String(s) => Value::String(crate::ai_agent::taint::redact_secrets_in_text(&s)),
        other => other,
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase();
    [
        "api_key",
        "apikey",
        "authorization",
        "bearer",
        "cookie",
        "credential",
        "keystore",
        "mnemonic",
        "nep2",
        "passphrase",
        "password",
        "pin",
        "private_key",
        "secret",
        "seed",
        "signer",
        "token",
        "wallet",
        "wif",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

/// Errors returned when constructing or verifying evidence items, bundles, and records.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EvidenceError {
    /// Evidence bundle contained no items.
    #[error("evidence bundle must not be empty")]
    EmptyBundle,
    /// Evidence item identifier was empty, oversized, or contained invalid characters.
    #[error("invalid evidence id: {0}")]
    InvalidId(String),
    /// Evidence bundle contained duplicate item identifiers.
    #[error("duplicate evidence id: {0}")]
    DuplicateId(String),
    /// Evidence item observed height exceeded the bundle tip height.
    #[error("evidence {evidence_id} has future height {observed}, tip is {tip}")]
    FutureHeight {
        /// Identifier of the offending evidence item.
        evidence_id: String,
        /// Height reported on the evidence item.
        observed: u32,
        /// Tip height of the enclosing bundle.
        tip: u32,
    },
    /// Evidence bundle schema version is unsupported.
    #[error("unsupported evidence schema version: {0}")]
    UnsupportedVersion(u16),
    /// Evidence record metadata or timestamps failed validation.
    #[error("evidence record metadata is invalid")]
    InvalidRecord,
    /// JSON serialization failed while computing an evidence digest.
    #[error("evidence record serialization failed")]
    Serialization,
    /// Stored record hash did not match the recomputed digest.
    #[error("evidence record content hash does not match")]
    RecordHashMismatch,
    /// Record header fields disagreed with the embedded [`EvidenceItem`].
    #[error("evidence record metadata does not match its item")]
    RecordMetadataMismatch,
    /// Record transaction hash disagreed with the embedded item field.
    #[error("evidence record transaction binding does not match its item")]
    TransactionBindingMismatch,
    /// Record authority is incompatible with its source and kind.
    #[error("evidence record authority is not valid for its source and kind")]
    InvalidAuthority,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursively_redacts_sensitive_fields() {
        let fields = BTreeMap::from([
            ("peer_count".to_owned(), serde_json::json!(3)),
            (
                "nested".to_owned(),
                serde_json::json!({"api_key": "must-not-escape", "state": "ok"}),
            ),
        ]);
        let evidence = EvidenceItem::new(
            "peer-state",
            EvidenceKind::PeerState,
            EvidenceSource::PeerSnapshot,
            10,
            fields,
        )
        .unwrap();
        assert_eq!(evidence.fields()["nested"]["api_key"], REDACTED);
        assert_eq!(evidence.fields()["peer_count"], 3);
    }

    #[test]
    fn transaction_execution_kind_preserves_stable_serde_names() {
        assert_eq!(
            serde_json::to_string(&EvidenceKind::TransactionExecution).unwrap(),
            r#""transaction_execution""#
        );
        assert_eq!(
            serde_json::from_str::<EvidenceKind>(r#""transaction_validation""#).unwrap(),
            EvidenceKind::TransactionValidation
        );
    }

    #[test]
    fn item_hash_is_content_bound_and_nonzero() {
        let first = EvidenceItem::new(
            "item-hash",
            EvidenceKind::ConsensusState,
            EvidenceSource::ConsensusSnapshot,
            7,
            BTreeMap::from([("view".to_owned(), serde_json::json!(1))]),
        )
        .unwrap();
        let second = EvidenceItem::new(
            "item-hash",
            EvidenceKind::ConsensusState,
            EvidenceSource::ConsensusSnapshot,
            7,
            BTreeMap::from([("view".to_owned(), serde_json::json!(2))]),
        )
        .unwrap();
        assert_ne!(first.content_hash().unwrap(), "00".repeat(32));
        assert_ne!(
            first.content_hash().unwrap(),
            second.content_hash().unwrap()
        );
    }
}
