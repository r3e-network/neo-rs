use super::*;
/// Fixed read-only diagnostic actions supported by the restricted probe worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeAction {
    /// Capture a bounded consensus state snapshot.
    ConsensusSnapshot,
    /// Capture a bounded mempool state snapshot.
    MempoolSnapshot,
    /// Replay a deterministic transaction preflight check.
    TransactionPreflight,
}

/// Compatibility alias for [`ProbeAction`].
pub type ProbeRequest = ProbeAction;

/// Catalog specification defining the maximum budget and observation kind for a [`ProbeAction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeActionSpec {
    /// Restricted probe action covered by this specification.
    pub action: ProbeAction,
    /// Hard maximum resource budget permitted for this action.
    pub maximum_budget: ProbeBudget,
    /// Observation kind identifier emitted in probe payloads.
    pub observation_kind: &'static str,
}

/// Fixed catalog of permitted [`ProbeAction`] values and their maximum resource budgets.
pub const PROBE_ACTION_CATALOG: [ProbeActionSpec; 3] = [
    ProbeActionSpec {
        action: ProbeAction::ConsensusSnapshot,
        maximum_budget: ProbeBudget {
            max_duration_ms: 5_000,
            max_output_bytes: 65_536,
            max_observations: 64,
        },
        observation_kind: "consensus_snapshot",
    },
    ProbeActionSpec {
        action: ProbeAction::MempoolSnapshot,
        maximum_budget: ProbeBudget {
            max_duration_ms: 3_000,
            max_output_bytes: 32_768,
            max_observations: 32,
        },
        observation_kind: "mempool_snapshot",
    },
    ProbeActionSpec {
        action: ProbeAction::TransactionPreflight,
        maximum_budget: ProbeBudget {
            max_duration_ms: 3_000,
            max_output_bytes: 65_536,
            max_observations: 64,
        },
        observation_kind: "transaction_preflight",
    },
];

/// Unsigned transaction bytes and matching SHA-256 hash bound to a [`ProbeJob`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeTransaction {
    /// Hex-encoded SHA-256 hash of `transaction_bytes`.
    pub transaction_hash: String,
    /// Raw unsigned serialized transaction payload.
    pub transaction_bytes: Vec<u8>,
}

impl ProbeTransaction {
    /// Validates payload size bounds and verifies `transaction_hash` matches `transaction_bytes`.
    pub fn validate(&self) -> Result<(), ProbeContractError> {
        if self.transaction_bytes.is_empty()
            || self.transaction_bytes.len() > MAX_PROBE_TRANSACTION_BYTES
            || !valid_hash(&self.transaction_hash)
            || hex_sha256(&self.transaction_bytes) != self.transaction_hash.to_ascii_lowercase()
        {
            return Err(ProbeContractError::InvalidTransaction);
        }
        Ok(())
    }

    /// Validates the transaction binding and computes its canonical SHA-256 hash.
    pub fn content_hash(&self) -> Result<String, ProbeContractError> {
        self.validate()?;
        hash_serializable(self)
    }
}

/// Chain tip and node instance context anchored to a [`ProbeJob`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeContext {
    /// Local chain height at which the probe was requested.
    pub observed_height: u32,
    /// Hex-encoded hash of the local chain tip block.
    pub tip_hash: String,
    /// Unix timestamp in milliseconds when the probe was requested.
    pub requested_at_unix_ms: u64,
    /// Identifier of the local node instance issuing the probe request.
    pub node_instance_id: String,
}

impl ProbeContext {
    /// Validates `tip_hash`, request timestamp, and `node_instance_id`.
    pub fn validate(&self) -> Result<(), ProbeContractError> {
        if !valid_hash(&self.tip_hash)
            || self.requested_at_unix_ms == 0
            || self.node_instance_id.is_empty()
            || self.node_instance_id.len() > 128
        {
            return Err(ProbeContractError::InvalidContext);
        }
        Ok(())
    }

    /// Validates the context and computes its canonical SHA-256 hash.
    pub fn content_hash(&self) -> Result<String, ProbeContractError> {
        self.validate()?;
        hash_serializable(self)
    }
}

/// Worker binary digest and version identity bound to a [`ProbeJob`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeBuild {
    /// Hex-encoded SHA-256 hash of the probe worker binary.
    pub binary_hash: String,
    /// Human-readable version string of the probe worker build.
    pub version: String,
}

impl ProbeBuild {
    /// Validates `binary_hash` and `version`.
    pub fn validate(&self) -> Result<(), ProbeContractError> {
        if !valid_hash(&self.binary_hash)
            || self.version.trim().is_empty()
            || self.version.len() > 128
        {
            return Err(ProbeContractError::InvalidBuild);
        }
        Ok(())
    }

    /// Validates the build metadata and computes its canonical SHA-256 hash.
    pub fn content_hash(&self) -> Result<String, ProbeContractError> {
        self.validate()?;
        hash_serializable(self)
    }
}

/// Execution time, output byte, and observation count limits for a [`ProbeJob`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeBudget {
    /// Maximum execution duration in milliseconds.
    pub max_duration_ms: u64,
    /// Maximum serialized observation payload size in bytes.
    pub max_output_bytes: u64,
    /// Maximum number of observation entries emitted.
    pub max_observations: u16,
}

impl ProbeBudget {
    /// Validates that all budget limits are non-zero and within both catalog and global caps.
    pub fn validate_for(self, action: ProbeAction) -> Result<(), ProbeContractError> {
        let maximum = PROBE_ACTION_CATALOG
            .iter()
            .find(|entry| entry.action == action)
            .expect("complete probe action catalog")
            .maximum_budget;
        if self.max_duration_ms == 0
            || self.max_output_bytes == 0
            || self.max_observations == 0
            || self.max_duration_ms > maximum.max_duration_ms
            || self.max_output_bytes > maximum.max_output_bytes
            || self.max_observations > maximum.max_observations
            || self.max_duration_ms > MAX_PROBE_DURATION_MS
            || self.max_output_bytes > MAX_PROBE_OUTPUT_BYTES
            || self.max_observations > MAX_PROBE_OBSERVATIONS
        {
            return Err(ProbeContractError::BudgetExceeded);
        }
        Ok(())
    }

    /// Validates non-zero budget limits and computes the canonical SHA-256 hash.
    pub fn content_hash(&self) -> Result<String, ProbeContractError> {
        if self.max_duration_ms == 0 || self.max_output_bytes == 0 || self.max_observations == 0 {
            return Err(ProbeContractError::BudgetExceeded);
        }
        hash_serializable(self)
    }
}
