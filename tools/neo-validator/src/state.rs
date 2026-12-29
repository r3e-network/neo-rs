//! Atomic validation watermarks and fail-closed proxy gate state.

use crate::upstream::NodeKind;
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_primitives::time_provider::unix_millis;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::array;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedGateState {
    phase: ValidationPhase,
    verified: Option<VerifiedPoint>,
    incident: Option<Incident>,
}

#[derive(Debug, Clone)]
struct GateState {
    phase: ValidationPhase,
    verified: Option<VerifiedPoint>,
    incident: Option<Incident>,
    upstreams: [UpstreamStatus; 2],
    generation: u64,
    state_path: Option<PathBuf>,
    loaded_from_disk: bool,
}

fn persist_gate_state(state: &GateState) -> Result<()> {
    let Some(path) = state.state_path.as_deref() else {
        return Ok(());
    };
    let snapshot = PersistedGateState {
        phase: state.phase,
        verified: state.verified.clone(),
        incident: state.incident.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&snapshot)?;
    neo_primitives::durable_fs::write_file_durable(path, &bytes)
        .map_err(|err| anyhow::anyhow!("persist gate state {}: {err}", path.display()))
}

#[derive(Debug)]
struct Inner {
    state: RwLock<GateState>,
    quarantine_epoch: AtomicU64,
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
                    state_path: None,
                    loaded_from_disk: false,
                }),
                quarantine_epoch: AtomicU64::new(0),
            }),
        }
    }
}

impl GateRegistry {
    /// Opens a durable [`GateRegistry`] backed by `path`, failing closed on corrupt JSON.
    pub fn open(path: &Path) -> Result<Self> {
        let (phase, verified, incident, loaded_from_disk) = match std::fs::read(path) {
            Ok(bytes) => {
                let persisted: PersistedGateState =
                    serde_json::from_slice(&bytes).map_err(|err| {
                        anyhow::anyhow!("corrupt gate state {}: {err}", path.display())
                    })?;
                (
                    persisted.phase,
                    persisted.verified,
                    persisted.incident,
                    true,
                )
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                (ValidationPhase::NotReady, None, None, false)
            }
            Err(err) => {
                return Err(anyhow::anyhow!(
                    "failed to read gate state {}: {err}",
                    path.display()
                ));
            }
        };
        Ok(Self {
            inner: Arc::new(Inner {
                state: RwLock::new(GateState {
                    phase,
                    verified,
                    incident,
                    upstreams: array::from_fn(|_| UpstreamStatus {
                        available: false,
                        detail: Some("initial validation has not completed".to_owned()),
                    }),
                    generation: 1,
                    state_path: Some(path.to_path_buf()),
                    loaded_from_disk,
                }),
                quarantine_epoch: AtomicU64::new(0),
            }),
        })
    }

    /// Returns a monotonic counter incremented on every quarantine or resume.
    pub fn quarantine_epoch(&self) -> u64 {
        self.inner.quarantine_epoch.load(Ordering::Acquire)
    }

    /// Returns whether this registry persists state to disk.
    pub fn is_persistent(&self) -> bool {
        self.inner.state.read().state_path.is_some()
    }

    /// Returns whether durable gate state was loaded from disk on startup.
    pub fn has_persisted_state(&self) -> bool {
        self.inner.state.read().loaded_from_disk
    }

    /// Returns the durably recorded verified block height, if any.
    pub fn persisted_verified_height(&self) -> Option<u32> {
        self.inner
            .state
            .read()
            .verified
            .as_ref()
            .map(|point| point.height)
    }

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
    ///
    /// Persists to disk before transitioning in-memory gates to `Healthy`.
    pub fn mark_verified(&self, point: VerifiedPoint) -> Result<()> {
        let mut state = self.inner.state.write();
        let mut next = state.clone();
        next.verified = Some(point);
        next.incident = None;
        next.phase = ValidationPhase::Healthy;
        next.upstreams.fill(UpstreamStatus {
            available: true,
            detail: None,
        });
        next.generation = next.generation.saturating_add(1);
        persist_gate_state(&next)?;
        if next.state_path.is_some() {
            next.loaded_from_disk = true;
        }
        *state = next;
        Ok(())
    }

    /// Records an incident, closes all upstream proxy gates immediately, and persists it.
    ///
    /// In-memory gates remain closed even if disk persistence fails.
    pub fn quarantine(
        &self,
        phase: ValidationPhase,
        height: u32,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Result<Incident> {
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
        self.inner.quarantine_epoch.fetch_add(1, Ordering::AcqRel);
        persist_gate_state(&state)?;
        if state.state_path.is_some() {
            state.loaded_from_disk = true;
        }
        Ok(incident)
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
        let prev_phase = state.phase;
        let prev_gen = state.generation;
        state.phase = ValidationPhase::Verifying;
        state.generation = state.generation.saturating_add(1);
        if let Err(err) = persist_gate_state(&state) {
            state.phase = prev_phase;
            state.generation = prev_gen;
            return Err(err);
        }
        if state.state_path.is_some() {
            state.loaded_from_disk = true;
        }
        self.inner.quarantine_epoch.fetch_add(1, Ordering::AcqRel);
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
        gates.mark_verified(point()).unwrap();
        let permit = gates.proxy_permit(NodeKind::NeoCli).unwrap();
        gates
            .quarantine(ValidationPhase::Mismatch, 8, "root_mismatch", "test")
            .unwrap();
        assert!(!gates.permit_is_current(NodeKind::NeoCli, permit));
    }

    #[test]
    fn recovery_requires_exact_incident_and_storage_baseline() {
        let gates = GateRegistry::default();
        gates.mark_verified(point()).unwrap();
        let incident = gates
            .quarantine(ValidationPhase::Mismatch, 8, "root_mismatch", "test")
            .unwrap();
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
            gates.mark_verified(point()).unwrap();
            gates.quarantine(phase, 8, "incident", "test").unwrap();
            let gen_before = gates.status().generation;
            gates.begin_verifying();
            assert_eq!(gates.status().phase, phase);
            assert_eq!(gates.status().generation, gen_before);
        }
    }

    #[test]
    fn test_quarantine_and_unverified_checkpoint_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate_state.json");
        let gates = GateRegistry::open(&path).unwrap();
        assert!(!gates.has_persisted_state());
        gates.mark_verified(point()).unwrap();
        let incident = gates
            .quarantine(ValidationPhase::Mismatch, 8, "receipt_diff", "bad")
            .unwrap();
        drop(gates);

        let reopened = GateRegistry::open(&path).unwrap();
        assert!(reopened.has_persisted_state());
        assert_eq!(reopened.status().phase, ValidationPhase::Mismatch);
        assert_eq!(reopened.persisted_verified_height(), Some(7));
        assert_eq!(
            reopened.status().incident.as_ref().map(|i| i.id.as_str()),
            Some(incident.id.as_str())
        );
    }

    #[test]
    fn mark_verified_and_quarantine_fail_closed_on_persist_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate_state.json");
        let gates = GateRegistry::open(&path).unwrap();
        // Make persistence fail by placing a directory at the target file path.
        std::fs::create_dir_all(&path).unwrap();
        assert!(gates.mark_verified(point()).is_err());
        assert_eq!(gates.status().phase, ValidationPhase::NotReady);

        assert!(
            gates
                .quarantine(ValidationPhase::Mismatch, 9, "bad", "persist fail")
                .is_err()
        );
        assert_eq!(gates.status().phase, ValidationPhase::Mismatch);
        assert!(gates.proxy_permit(NodeKind::NeoCli).is_err());
    }
}
