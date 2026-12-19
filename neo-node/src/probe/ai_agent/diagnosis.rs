use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::probe::ai_agent::evidence::{
    EVIDENCE_SCHEMA_VERSION, EvidenceBundle, EvidenceError, EvidenceKind,
};
use crate::probe::ai_agent::stall::StallLevel;

pub(crate) const DIAGNOSIS_SCHEMA_VERSION: u16 = 1;

/// Fixed advisory actions a model diagnosis is permitted to recommend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionId {
    /// Continue passive observation without operator intervention.
    ObserveOnly,
    /// Alert an operator to inspect the stall condition.
    AlertOperator,
    /// Capture an additional consensus diagnostic snapshot.
    CaptureConsensusSnapshot,
    /// Request manual validator review for higher-severity stalls.
    RequestValidatorReview,
    /// Recommend entering safe maintenance mode for severe stalls.
    EnterSafeMaintenance,
}

/// Policy gating minimum stall severity and evidence required for an [`ActionId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionPolicy {
    /// Advisory action identifier governed by this policy entry.
    pub id: ActionId,
    /// Minimum deterministic stall level required before recommending this action.
    pub minimum_level: StallLevel,
    /// Evidence kind that must be cited to justify this action.
    pub required_evidence: EvidenceKind,
    /// Whether human operator approval is required before acting on the recommendation.
    pub requires_human_approval: bool,
}

/// Fixed catalog of allowed advisory actions and their validation policies.
pub const ACTION_CATALOG: [ActionPolicy; 5] = [
    ActionPolicy {
        id: ActionId::ObserveOnly,
        minimum_level: StallLevel::Level1,
        required_evidence: EvidenceKind::DetectorFinding,
        requires_human_approval: false,
    },
    ActionPolicy {
        id: ActionId::AlertOperator,
        minimum_level: StallLevel::Level1,
        required_evidence: EvidenceKind::DetectorFinding,
        requires_human_approval: false,
    },
    ActionPolicy {
        id: ActionId::CaptureConsensusSnapshot,
        minimum_level: StallLevel::Level1,
        required_evidence: EvidenceKind::ConsensusState,
        requires_human_approval: true,
    },
    ActionPolicy {
        id: ActionId::RequestValidatorReview,
        minimum_level: StallLevel::Level2,
        required_evidence: EvidenceKind::ValidatorState,
        requires_human_approval: true,
    },
    ActionPolicy {
        id: ActionId::EnterSafeMaintenance,
        minimum_level: StallLevel::Level3,
        required_evidence: EvidenceKind::ConsensusState,
        requires_human_approval: true,
    },
];

/// Single advisory action recommended by a validated [`Diagnosis`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRecommendation {
    /// Action identifier selected from [`ACTION_CATALOG`].
    pub action: ActionId,
    /// Explanation supporting why the action is recommended.
    pub rationale: String,
    /// Evidence item identifiers cited to justify this action.
    pub evidence_refs: Vec<String>,
}

/// Structured advisory diagnosis returned by a model provider and validated locally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Diagnosis {
    /// Diagnosis payload schema version.
    pub schema_version: u16,
    /// Schema version of the evidence bundle referenced by this diagnosis.
    pub evidence_schema_version: u16,
    /// Chain height observed when the diagnosis was produced.
    pub observed_height: u32,
    /// Concise summary of the stall condition.
    pub summary: String,
    /// Assessed root cause of the stall.
    pub root_cause: String,
    /// Model confidence expressed in basis points (`0..=10_000`).
    pub confidence_bps: u16,
    /// Distinct identifiers of evidence items cited by this diagnosis.
    pub evidence_refs: Vec<String>,
    /// Advisory action recommendations bounded by [`ACTION_CATALOG`].
    pub actions: Vec<ActionRecommendation>,
}

/// Deterministic validator enforcing schema, freshness, evidence, and catalog bounds on [`Diagnosis`].
#[derive(Debug, Clone, Copy)]
pub struct DiagnosisValidator {
    max_height_age: u32,
}

impl DiagnosisValidator {
    /// Creates a validator rejecting evidence or diagnoses older than `max_height_age` blocks.
    #[must_use]
    pub const fn new(max_height_age: u32) -> Self {
        Self { max_height_age }
    }

    /// Parses a bare JSON model response and validates it against `evidence`, `level`, and `current_height`.
    pub fn parse_and_validate(
        &self,
        raw: &str,
        evidence: &EvidenceBundle,
        level: StallLevel,
        current_height: u32,
    ) -> Result<Diagnosis, DiagnosisError> {
        if raw.trim_start().starts_with("```") {
            return Err(DiagnosisError::NonJsonEnvelope);
        }
        let diagnosis: Diagnosis = serde_json::from_str(raw)
            .map_err(|error| DiagnosisError::InvalidJson(error.to_string()))?;
        self.validate(&diagnosis, evidence, level, current_height)?;
        Ok(diagnosis)
    }

    /// Validates a parsed [`Diagnosis`] against supplied evidence, stall level, and height bounds.
    pub fn validate(
        &self,
        diagnosis: &Diagnosis,
        evidence: &EvidenceBundle,
        level: StallLevel,
        current_height: u32,
    ) -> Result<(), DiagnosisError> {
        evidence.validate()?;
        if diagnosis.schema_version != DIAGNOSIS_SCHEMA_VERSION
            || diagnosis.evidence_schema_version != EVIDENCE_SCHEMA_VERSION
        {
            return Err(DiagnosisError::UnsupportedVersion);
        }
        if diagnosis.observed_height > current_height
            || current_height.saturating_sub(diagnosis.observed_height) > self.max_height_age
        {
            return Err(DiagnosisError::StaleHeight {
                observed: diagnosis.observed_height,
                current: current_height,
            });
        }
        if diagnosis.summary.trim().is_empty()
            || diagnosis.root_cause.trim().is_empty()
            || diagnosis.summary.len() > 2_048
            || diagnosis.root_cause.len() > 2_048
            || diagnosis.confidence_bps > 10_000
        {
            return Err(DiagnosisError::InvalidContent);
        }
        if diagnosis.evidence_refs.is_empty() {
            return Err(DiagnosisError::MissingEvidence);
        }
        let referenced = unique_references(&diagnosis.evidence_refs)?;
        for reference in &referenced {
            let item = evidence
                .items
                .iter()
                .find(|item| item.id == *reference)
                .ok_or_else(|| DiagnosisError::UnknownEvidence(reference.clone()))?;
            if item.observed_height > current_height
                || current_height.saturating_sub(item.observed_height) > self.max_height_age
            {
                return Err(DiagnosisError::StaleEvidence(reference.clone()));
            }
        }

        let mut actions = BTreeSet::new();
        for recommendation in &diagnosis.actions {
            if !actions.insert(recommendation.action) {
                return Err(DiagnosisError::DuplicateAction(recommendation.action));
            }
            if recommendation.rationale.trim().is_empty()
                || recommendation.rationale.len() > 2_048
                || recommendation.evidence_refs.is_empty()
            {
                return Err(DiagnosisError::InvalidContent);
            }
            let policy = ACTION_CATALOG
                .iter()
                .find(|policy| policy.id == recommendation.action)
                .ok_or(DiagnosisError::UnknownAction)?;
            if level < policy.minimum_level {
                return Err(DiagnosisError::ActionNotAllowed(recommendation.action));
            }
            let action_references = unique_references(&recommendation.evidence_refs)?;
            let mut required_kind_present = false;
            for reference in action_references {
                if !referenced.contains(&reference) {
                    return Err(DiagnosisError::UnknownEvidence(reference));
                }
                let item = evidence
                    .items
                    .iter()
                    .find(|item| item.id == reference)
                    .ok_or_else(|| DiagnosisError::UnknownEvidence(reference.clone()))?;
                required_kind_present |= item.kind == policy.required_evidence;
            }
            if !required_kind_present {
                return Err(DiagnosisError::MissingActionEvidence(recommendation.action));
            }
        }
        Ok(())
    }
}

fn unique_references(references: &[String]) -> Result<BTreeSet<String>, DiagnosisError> {
    let mut unique = BTreeSet::new();
    for reference in references {
        if reference.is_empty() || !unique.insert(reference.clone()) {
            return Err(DiagnosisError::InvalidEvidenceReferences);
        }
    }
    Ok(unique)
}

/// Errors returned when parsing or validating a model [`Diagnosis`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DiagnosisError {
    /// Model output was wrapped in Markdown fences or non-JSON framing.
    #[error("model output must be a bare JSON object")]
    NonJsonEnvelope,
    /// Model output could not be deserialized as strict JSON.
    #[error("model output is not valid strict JSON: {0}")]
    InvalidJson(String),
    /// Diagnosis or evidence schema version is unsupported.
    #[error("diagnostic schema version is unsupported")]
    UnsupportedVersion,
    /// Textual fields or confidence bounds failed validation.
    #[error("diagnostic content is empty, oversized, or out of range")]
    InvalidContent,
    /// Diagnosis cited no evidence items.
    #[error("diagnosis must reference evidence")]
    MissingEvidence,
    /// Evidence reference list contained empty or duplicate identifiers.
    #[error("invalid or duplicate evidence references")]
    InvalidEvidenceReferences,
    /// Diagnosis or action cited an evidence identifier absent from the bundle.
    #[error("diagnosis references unknown evidence: {0}")]
    UnknownEvidence(String),
    /// Referenced evidence item is outside the permitted height window.
    #[error("diagnosis references stale evidence: {0}")]
    StaleEvidence(String),
    /// Diagnosis observed height is ahead of or too far behind `current_height`.
    #[error("diagnosis height {observed} is stale or ahead of current height {current}")]
    StaleHeight {
        /// Height claimed in the diagnosis.
        observed: u32,
        /// Current local chain height.
        current: u32,
    },
    /// Action identifier was not found in [`ACTION_CATALOG`].
    #[error("model selected an action outside the catalog")]
    UnknownAction,
    /// Same action appeared more than once in a diagnosis.
    #[error("action is duplicated: {0:?}")]
    DuplicateAction(ActionId),
    /// Recommended action requires a higher stall level than observed.
    #[error("action is not allowed for the detected stall level: {0:?}")]
    ActionNotAllowed(ActionId),
    /// Recommended action lacked an evidence item of its required kind.
    #[error("action lacks evidence of its required kind: {0:?}")]
    MissingActionEvidence(ActionId),
    /// Underlying evidence bundle failed validation.
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
}
