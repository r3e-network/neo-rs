//! Atomic validation watermarks and fail-closed proxy gate state.

use crate::validator::upstream::NodeKind;
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_primitives::time_provider::unix_millis;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::array;
use std::sync::Arc;

/// Operational phase of the validator state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationPhase {
    /// Initial startup state before baseline verification completes.
    NotReady,
    /// Actively polling and verifying new blocks against both upstreams.
    Verifying,
    /// Both upstreams and local execution agree on the latest verified tip.
    Healthy,
    /// A block, state root, or execution receipt diverged; proxies are quarantined.
    Mismatch,
    /// Required upstream evidence or configuration capabilities are missing.
    CapabilityError,
    /// Local block execution or storage persistence encountered an error.
    ExecutorError,
}

/// Verified block height, block hash, and state root watermark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedPoint {
    /// Block index of the verified watermark.
    pub height: u32,
    /// Hash of the verified block.
    pub block_hash: UInt256,
    /// Verified MPT state root hash at `height`.
    pub state_root: UInt256,
}

/// Recorded quarantine incident requiring explicit administrative recovery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Incident {
    /// Unique incident identifier.
    pub id: String,
    /// Block height associated with the incident.
    pub height: u32,
    /// Short machine-readable incident classification code.
    pub code: String,
    /// Human-readable description of the failure.
    pub detail: String,
    /// Unix timestamp in milliseconds when the incident was recorded.
    pub observed_at_unix_ms: u64,
}

/// Availability status reported for a single upstream node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamStatus {
    /// Whether the upstream node is currently healthy and reachable.
    pub available: bool,
    /// Optional diagnostic reason when the upstream is unavailable or quarantined.
    pub detail: Option<String>,
}

/// Snapshot of overall validator health, verified watermark, and upstream states.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatorStatus {
    /// Current validation phase.
    pub phase: ValidationPhase,
    /// Latest verified block and state-root watermark, if any.
    pub verified: Option<VerifiedPoint>,
    /// Active quarantine incident, if any.
    pub incident: Option<Incident>,
    /// Health status of the `neo-cli` upstream.
    pub neo_cli: UpstreamStatus,
    /// Health status of the `neo-go` upstream.
    pub neo_go: UpstreamStatus,
    /// Monotonically increasing state generation counter.
    pub generation: u64,
}

/// Point-in-time authorization token pinning a proxied RPC call to a verified height.
#[derive(Debug, Clone, Copy)]
pub struct ProxyPermit {
    /// State generation captured when the permit was issued.
    pub generation: u64,
    /// Verified block height pinned by this permit.
    pub verified_height: u32,
}

#[derive(Debug)]
struct GateState {
    phase: ValidationPhase,
    verified: Option<VerifiedPoint>,
    incident: Option<Incident>,
    upstreams: [UpstreamStatus; 2],
    generation: u64,
}

#[derive(Debug)]
struct Inner {
    state: RwLock<GateState>,
}

/// Shared thread-safe registry coordinating validator phases, permits, and quarantine state.
#[derive(Debug, Clone)]
pub struct GateRegistry {
    inner: Arc<Inner>,
}

impl Default for GateRegistry {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: RwLock::new(GateState {
                    phase: ValidationPhase::NotReady,
                    verified: None,
                    incident: None,
                    upstreams: array::from_fn(|_| UpstreamStatus {
                        available: false,
                        detail: Some("initial validation has not completed".to_owned()),
                    }),
                    generation: 1,
                }),
            }),
        }
    }
}

impl GateRegistry {
    /// Returns a consistent snapshot of the current validator status.
    pub fn status(&self) -> ValidatorStatus {
        let state = self.inner.state.read();
        ValidatorStatus {
            phase: state.phase,
            verified: state.verified.clone(),
            incident: state.incident.clone(),
            neo_cli: state.upstreams[0].clone(),
            neo_go: state.upstreams[1].clone(),
            generation: state.generation,
        }
    }

    /// Transitions the phase to [`ValidationPhase::Verifying`] unless quarantined or already verifying.
    pub fn begin_verifying(&self) {
        let mut state = self.inner.state.write();
        if !matches!(
            state.phase,
            ValidationPhase::Mismatch
                | ValidationPhase::CapabilityError
                | ValidationPhase::ExecutorError
                | ValidationPhase::Verifying
        ) {
            state.phase = ValidationPhase::Verifying;
            state.generation = state.generation.saturating_add(1);
        }
    }

    /// Updates availability status for `kind`, bumping the generation if it changed.
    pub fn mark_upstream(&self, kind: NodeKind, available: bool, detail: Option<String>) {
        let mut state = self.inner.state.write();
        let upstream = &mut state.upstreams[index(kind)];
        if upstream.available != available || upstream.detail != detail {
            *upstream = UpstreamStatus { available, detail };
            state.generation = state.generation.saturating_add(1);
        }
    }

    /// Records a new verified watermark, clears active incidents, and opens proxy gates.
    pub fn mark_verified(&self, point: VerifiedPoint) {
        let mut state = self.inner.state.write();
        state.verified = Some(point);
        state.incident = None;
        state.phase = ValidationPhase::Healthy;
        state.upstreams.fill(UpstreamStatus {
            available: true,
            detail: None,
        });
        state.generation = state.generation.saturating_add(1);
    }

    /// Records an incident, transitions to `phase`, and closes all upstream proxy gates.
    pub fn quarantine(
        &self,
        phase: ValidationPhase,
        height: u32,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Incident {
        let code = code.into();
        let detail = detail.into();
        let mut state = self.inner.state.write();
        let generation = state.generation.saturating_add(1);
        let incident = Incident {
            id: format!("{}:{height}:{generation}", unix_millis()),
            height,
            code,
            detail: detail.clone(),
            observed_at_unix_ms: unix_millis(),
        };
        state.incident = Some(incident.clone());
        state.phase = phase;
        state.upstreams.fill(UpstreamStatus {
            available: false,
            detail: Some(detail),
        });
        state.generation = generation;
        incident
    }

    /// Issues a [`ProxyPermit`] for `kind` only when the validator and upstream are healthy.
    pub fn proxy_permit(&self, kind: NodeKind) -> Result<ProxyPermit> {
        let state = self.inner.state.read();
        if state.phase != ValidationPhase::Healthy {
            bail!("validator is {:?}, not healthy", state.phase);
        }
        if !state.upstreams[index(kind)].available {
            bail!("upstream {} is quarantined", kind.as_str());
        }
        let verified = state
            .verified
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no verified blockchain watermark"))?;
        Ok(ProxyPermit {
            generation: state.generation,
            verified_height: verified.height,
        })
    }

    /// Returns `true` if `permit` still matches the current generation, healthy phase, and upstream.
    pub fn permit_is_current(&self, kind: NodeKind, permit: ProxyPermit) -> bool {
        let state = self.inner.state.read();
        state.generation == permit.generation
            && state.phase == ValidationPhase::Healthy
            && state.upstreams[index(kind)].available
            && state
                .verified
                .as_ref()
                .is_some_and(|point| point.height == permit.verified_height)
    }

    /// Validates that a recoverable incident can be resumed without mutating state.
    pub fn validate_resume(
        &self,
        incident_id: &str,
        height: u32,
        hash: &UInt256,
        local_height: Option<u32>,
    ) -> Result<()> {
        let state = self.inner.state.read();
        validate_resume_state(&state, incident_id, height, hash, local_height)
    }

    /// Clears a matching recoverable incident and re-enters verification when local height matches `height`.
    pub fn resume(
        &self,
        incident_id: &str,
        height: u32,
        hash: &UInt256,
        local_height: Option<u32>,
    ) -> Result<()> {
        let mut state = self.inner.state.write();
        validate_resume_state(&state, incident_id, height, hash, local_height)?;
        state.phase = ValidationPhase::Verifying;
        state.generation = state.generation.saturating_add(1);
        Ok(())
    }
}

fn validate_resume_state(
    state: &GateState,
    incident_id: &str,
    height: u32,
    hash: &UInt256,
    local_height: Option<u32>,
) -> Result<()> {
    if !matches!(
        state.phase,
        ValidationPhase::Mismatch
            | ValidationPhase::CapabilityError
            | ValidationPhase::ExecutorError
    ) {
        bail!("no recoverable validation incident is active");
    }
    let incident = state
        .incident
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("active incident record is missing"))?;
    if incident.id != incident_id {
        bail!("incident id does not match the active incident");
    }
    let verified = state
        .verified
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no verified recovery baseline exists"))?;
    if verified.height != height || &verified.block_hash != hash {
        bail!("recovery baseline does not match the verified watermark");
    }
    if local_height != Some(height) {
        bail!(
            "local executor height {local_height:?} differs from recovery baseline {height}; repair or rebuild validator storage instead of clearing the incident"
        );
    }
    Ok(())
}

impl ValidatorStatus {
    /// Returns the [`UpstreamStatus`] entry for the specified upstream node kind.
    pub fn upstream(&self, kind: NodeKind) -> &UpstreamStatus {
        match kind {
            NodeKind::NeoCli => &self.neo_cli,
            NodeKind::NeoGo => &self.neo_go,
        }
    }
}

fn index(kind: NodeKind) -> usize {
    match kind {
        NodeKind::NeoCli => 0,
        NodeKind::NeoGo => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point() -> VerifiedPoint {
        VerifiedPoint {
            height: 7,
            block_hash: UInt256::zero(),
            state_root: UInt256::zero(),
        }
    }

    #[test]
    fn permit_is_revoked_when_incident_occurs_during_request() {
        let gates = GateRegistry::default();
        gates.mark_verified(point());
        let permit = gates.proxy_permit(NodeKind::NeoCli).unwrap();
        gates.quarantine(ValidationPhase::Mismatch, 8, "root_mismatch", "test");
        assert!(!gates.permit_is_current(NodeKind::NeoCli, permit));
    }

    #[test]
    fn recovery_requires_exact_incident_and_storage_baseline() {
        let gates = GateRegistry::default();
        gates.mark_verified(point());
        let incident = gates.quarantine(ValidationPhase::Mismatch, 8, "root_mismatch", "test");
        assert!(
            gates
                .resume(&incident.id, 7, &UInt256::zero(), Some(8))
                .is_err()
        );
        gates
            .resume(&incident.id, 7, &UInt256::zero(), Some(7))
            .unwrap();
        assert_eq!(gates.status().phase, ValidationPhase::Verifying);
        assert!(gates.status().incident.is_some(), "evidence is retained");
    }

    #[test]
    fn begin_verifying_never_clears_quarantined_phases() {
        for phase in [
            ValidationPhase::Mismatch,
            ValidationPhase::CapabilityError,
            ValidationPhase::ExecutorError,
        ] {
            let gates = GateRegistry::default();
            gates.mark_verified(point());
            gates.quarantine(phase, 8, "incident", "test");
            let gen_before = gates.status().generation;
            gates.begin_verifying();
            assert_eq!(gates.status().phase, phase);
            assert_eq!(gates.status().generation, gen_before);
        }
    }
}
