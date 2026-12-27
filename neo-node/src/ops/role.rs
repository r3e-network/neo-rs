//! Small, non-secret role snapshots shared by readiness, metrics and the admin console.

use crate::config::{NodeConfig, NodeRole};
use crate::consensus::{DbftConsensusController, DbftProgress, DbftRound, Election};
use crate::ops::health::IndexerHealth;
use anyhow::{Context, Result};
use neo_cryptography::ECPoint;
use neo_execution::{LedgerContract, NeoToken, Role, role_management::RoleManagement};
use neo_oracle::OracleService;
use neo_system::{NeoSystem, state_service::StateServiceVerification};
use parking_lot::RwLock;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RoleStatus {
    pub role: NodeRole,
    pub state: &'static str,
    pub ready: bool,
    pub observed_height: Option<u32>,
    #[serde(flatten)]
    details: Value,
    #[serde(flatten)]
    initial_sync: Option<InitialSyncPeers>,
    #[serde(flatten)]
    pub(super) worker: Option<DesignatedWorker>,
}

/// The counts belong to one failed admission check. Never infer the cause
/// from an independently sampled health peer count after admission.
#[derive(Debug, Clone, Copy, Serialize)]
struct InitialSyncPeers {
    initial_sync_peers: usize,
    min_sync_peers: usize,
}

impl InitialSyncPeers {
    fn from_round(round: Option<DbftRound>) -> Option<Self> {
        let DbftRound::InitialSyncPeers {
            observed, minimum, ..
        } = round?
        else {
            return None;
        };
        Some(Self {
            initial_sync_peers: observed,
            min_sync_peers: minimum,
        })
    }
}

/// An Oracle or state voter may keep processing messages while signing is
/// suspended. Keep activity typed so a stale tip can invalidate only the
/// current readiness, without rewriting history or losing pending work.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub(super) struct DesignatedWorker {
    pub worker_running: bool,
    pub service_active: bool,
    pub required_signatures: usize,
    pub voting: Option<crate::state_validator::Progress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oracle: Option<neo_oracle::service::OracleProgress>,
}

impl DesignatedWorker {
    fn synchronizing(&mut self) {
        self.service_active = false;
        if let Some(vote) = &mut self.voting {
            vote.active = false;
            vote.synchronized = false;
            vote.local_root = None;
            vote.last_validated = None;
        }
    }
}

#[derive(Debug)]
pub(crate) struct RoleMonitor {
    system: std::sync::Weak<NeoSystem>,
    role: NodeRole,
    key: Option<ECPoint>,
    wants_consensus: bool,
    last: RwLock<RoleStatus>,
}

// The indexes and the chain use different stores. A cursor ahead of the
// chain can describe a different backup, so it is not a current snapshot.
pub(super) fn current_index(index: Option<IndexerHealth>, height: u32) -> bool {
    index.is_some_and(|i| !i.disabled && i.error_count == 0 && i.indexed_height == Some(height))
}

impl RoleMonitor {
    pub(crate) fn install(
        system: &Arc<NeoSystem>,
        config: &NodeConfig,
    ) -> Result<Option<Arc<Self>>> {
        let Some(role) = config.role else {
            return Ok(None);
        };
        let monitor = Arc::new(Self {
            system: Arc::downgrade(system),
            role,
            key: config.role_key()?,
            wants_consensus: config.dbft.as_ref().is_some_and(|s| s.enabled),
            last: RwLock::new(RoleStatus {
                role,
                state: "starting",
                ready: false,
                observed_height: None,
                details: json!({}),
                initial_sync: None,
                worker: None,
            }),
        });
        system.add_service::<Self, _>(monitor.clone())?;
        Ok(Some(monitor))
    }

    pub(crate) fn status(&self) -> RoleStatus {
        // A header may arrive between two samples. A cached observation
        // cannot authorize a signing role at a different tip. This path is
        // also called under the health lock, so never open a snapshot or
        // look up workers here. Preserve the last sample and historical votes.
        let mut status = self.last.read().clone();
        let validator =
            self.wants_consensus && matches!(self.role, NodeRole::Candidate | NodeRole::Consensus);
        // Standby is ready for a candidate but not a fixed consensus seat.
        // Either observation requires the same current election.
        if (status.ready || status.state == "standby" || status.initial_sync.is_some())
            && (validator || status.worker.is_some())
            && let Some(height) = status.observed_height
            && !self
                .system
                .upgrade()
                .is_some_and(|s| s.signing_tip_is_current(height))
        {
            status.ready = false;
            if validator {
                status.state = "waiting_for_round";
                status.details["signing_height"] = Value::Null;
                status.initial_sync = None;
            } else if let Some(worker) = &mut status.worker {
                status.state = "synchronizing";
                worker.synchronizing();
            }
        }
        status
    }

    /// Election data belongs to the sampled height. The console also shows
    /// the running task, so reconcile its decision and votes in a single read.
    /// The full worker lookup runs outside the health and monitor locks.
    #[cfg(feature = "admin")]
    pub(crate) fn live_status(&self) -> (RoleStatus, Option<DbftProgress>) {
        let mut status = self.status();
        let progress = self.reconcile_round(&mut status);
        (status, progress)
    }

    /// A round can start or stop without a new block. Keep the captured
    /// election and reconcile the signer and vote progress from one live
    /// controller read. Never hold the health or role lock here.
    pub(crate) fn reconcile_round(&self, status: &mut RoleStatus) -> Option<DbftProgress> {
        let height = status.observed_height?;
        if !self.wants_consensus || !matches!(self.role, NodeRole::Candidate | NodeRole::Consensus)
        {
            return None;
        }
        let round = self.round_at(height);
        let elected = status.details["validator_for_next_block"].as_bool();
        let (state, ready, signing) = self.round_status(elected, round);
        status.state = state;
        status.ready = ready;
        status.initial_sync = InitialSyncPeers::from_round(round);
        status.details["signing_height"] = json!(signing);
        status.details["dbft_running"] = json!(round.is_some());
        round?.progress(std::time::Instant::now())
    }

    fn consensus_controller(&self) -> Option<Arc<DbftConsensusController>> {
        self.system
            .upgrade()?
            .get_service::<DbftConsensusController>()
            .ok()?
    }

    fn round_at(&self, height: u32) -> Option<DbftRound> {
        self.consensus_controller()?.round_at(height)
    }

    /// Read the local watchdog outside the role and health locks. Its restart
    /// budget can be exhausted even when there is no longer a live round.
    pub(super) fn recovery_status(&self) -> Option<crate::consensus::RecoveryStatus> {
        if !self.wants_consensus || !matches!(self.role, NodeRole::Candidate | NodeRole::Consensus)
        {
            return None;
        }
        self.consensus_controller()?.recovery_status()
    }

    fn round_status(
        &self,
        elected: Option<bool>,
        round: Option<DbftRound>,
    ) -> (&'static str, bool, Option<u32>) {
        if !self.wants_consensus {
            let state = if elected == Some(true) {
                "elected_observer"
            } else {
                "observer"
            };
            return (state, true, None);
        }
        match round {
            None => ("stopped", false, None),
            Some(DbftRound::SignerUnavailable(_)) => ("signer_unavailable", false, None),
            Some(DbftRound::Validating { height, .. }) => ("validating", true, Some(height)),
            Some(DbftRound::Standby(_)) if elected == Some(false) => {
                ("standby", self.role == NodeRole::Candidate, None)
            }
            _ => ("waiting_for_round", false, None),
        }
    }

    pub(crate) fn requires_current_indexes(&self) -> bool {
        matches!(self.role, NodeRole::Exchange | NodeRole::Archive)
    }

    /// Publish the index observations against the exact height sampled with
    /// them. The metrics pump holds the health write lock here, so this must
    /// never look up services, take a store snapshot or sample the tip again.
    pub(crate) fn update_indexes(
        &self,
        height: u32,
        fast_sync: bool,
        logs: Option<IndexerHealth>,
        tokens: Option<IndexerHealth>,
    ) {
        debug_assert!(self.requires_current_indexes());
        let indexes = current_index(logs, height) && current_index(tokens, height);
        let ready = indexes && !fast_sync;
        self.record(RoleStatus {
            role: self.role,
            state: if ready { "running" } else { "indexing" },
            ready,
            observed_height: Some(height),
            initial_sync: None,
            worker: None,
            details: json!({
                "indexes_caught_up": indexes,
                "application_logs_height": logs.and_then(|i| i.indexed_height),
                "tokens_tracker_height": tokens.and_then(|i| i.indexed_height),
            }),
        });
    }

    pub(crate) fn unavailable(&self) {
        self.record(RoleStatus {
            role: self.role,
            state: "unavailable",
            ready: false,
            observed_height: None,
            details: json!({}),
            initial_sync: None,
            worker: None,
        });
    }

    pub(crate) fn update(
        &self,
        system: &NeoSystem,
        logs: Option<IndexerHealth>,
        tokens: Option<IndexerHealth>,
    ) {
        if self.requires_current_indexes() {
            self.update_indexes(
                system.current_block_index(),
                system.context().is_fast_sync_mode(),
                logs,
                tokens,
            );
            return;
        }
        match self.observe(system) {
            Ok(current) => self.record(current),
            Err(err) => {
                tracing::debug!(target: "neo::role", role = %self.role, %err, "role view unavailable");
                self.unavailable();
            }
        }
    }

    fn record(&self, current: RoleStatus) {
        let mut last = self.last.write();
        if last.state != current.state {
            tracing::info!(target: "neo::role", role = %self.role, state = current.state, height = current.observed_height, "role status changed");
        }
        *last = current;
    }

    fn observe(&self, system: &NeoSystem) -> Result<RoleStatus> {
        let role = self.role;
        let mut height = system.current_block_index();
        let mut worker = None;
        let mut initial_sync = None;
        let (state, ready, details) = match role {
            NodeRole::Candidate | NodeRole::Consensus => {
                let snap = system.try_read_snapshot()?;
                let election = Election::read(&snap, system.settings())?;
                height = election.height;
                let votes = self
                    .key
                    .as_ref()
                    .map(|key| NeoToken::new().get_candidate_vote_snapshot(snap.data_cache(), key))
                    .transpose()?;
                let registered = votes.as_ref().map(|v| v >= &0.into());
                let votes = votes.filter(|v| v >= &0.into()).map(|v| v.to_string());
                let member = self
                    .key
                    .as_ref()
                    .map(|key| election.committee.contains(key));
                let elected = self
                    .key
                    .as_ref()
                    .map(|key| election.validators.contains(key));
                let controller = system.get_service::<DbftConsensusController>()?;
                let round = controller.as_ref().and_then(|c| c.round_at(height));
                initial_sync = InitialSyncPeers::from_round(round);
                let running = round.is_some();
                let (state, ready, signing) = self.round_status(elected, round);
                (
                    state,
                    ready,
                    json!({
                        "registered": registered, "votes": votes, "committee": member,
                        "committee_count": election.committee.len(), "validator_for_next_block": elected,
                        "validator_count": election.validators.len(), "dbft_running": running, "signing_height": signing,
                    }),
                )
            }
            NodeRole::Council => {
                // The persisted committee at H can include members outside the
                // H+1 validator set. Neither an election prediction nor a dBFT
                // controller can establish current committee membership.
                let snapshot = system.try_read_snapshot()?;
                let cache = snapshot.data_cache();
                height = LedgerContract::new().current_index(cache)?;
                let committee = NeoToken::new()
                    .committee_from_snapshot(cache)
                    .filter(|keys| keys.len() == system.settings().committee_members_count())
                    .context("missing or incomplete persisted committee")?;
                let member = self.key.as_ref().map(|key| committee.contains(key));
                (
                    if member == Some(true) {
                        "committee_member"
                    } else {
                        "observer"
                    },
                    true,
                    json!({
                        "committee": member, "committee_count": committee.len(),
                        "dbft_running": false, "signing_height": null,
                    }),
                )
            }
            NodeRole::Oracle | NodeRole::StateValidator => {
                let snap = system.try_read_snapshot()?;
                let cache = snap.data_cache();
                height = LedgerContract::new().current_index(cache)?;
                let kind = if role == NodeRole::Oracle {
                    Role::Oracle
                } else {
                    Role::StateValidator
                };
                // Oracle requests are processed for h+1. A state root attests h.
                let designation_height = if role == NodeRole::Oracle {
                    height
                        .checked_add(1)
                        .ok_or_else(|| anyhow::anyhow!("no next Oracle height"))?
                } else {
                    height
                };
                let nodes = RoleManagement::new().get_designated_by_role_at(
                    cache,
                    kind,
                    designation_height,
                )?;
                let designated = self.key.as_ref().map(|k| nodes.contains(k));
                let mut service = DesignatedWorker {
                    required_signatures: neo_primitives::consensus::required_signatures(
                        nodes.len(),
                    ),
                    ..Default::default()
                };
                let mut signer_unavailable = false;
                if role == NodeRole::Oracle {
                    if let Some(oracle) = system.get_service::<OracleService>()? {
                        service.worker_running = oracle.workers_running();
                        service.service_active = service.worker_running && oracle.ready_for(&nodes);
                        service.oracle = Some(oracle.progress());
                    }
                } else if let Some(voter) =
                    system.get_service::<crate::state_validator::StateVoter>()?
                {
                    service.worker_running = !voter.stopped();
                    let mut progress = voter.progress();
                    signer_unavailable = !system
                        .get_service::<StateServiceVerification>()?
                        .is_some_and(|s| s.is_armed())
                        || !self.key.as_ref().is_some_and(|key| {
                            let account =
                                neo_execution::Contract::create_signature_contract(key.clone())
                                    .script_hash();
                            crate::state_validator::account_available(system, &account)
                        });
                    // Recheck a cached tick against this probe's ledger view.
                    // The root may trail the tip within one assignment.
                    if signer_unavailable
                        || designated != Some(true)
                        || (progress.active
                            && match progress.local_root {
                                Some(index) => !crate::state_validator::root_is_current(
                                    cache, height, index, &nodes,
                                )?,
                                None => true,
                            })
                    {
                        progress.unavailable(false);
                    }
                    service.service_active = service.worker_running && progress.active;
                    service.voting = Some(progress);
                }
                let synchronized = system.signing_tip_is_current(height);
                if !synchronized {
                    service.synchronizing();
                }
                let ready = service.service_active && !nodes.is_empty() && designated == Some(true);
                let state = if ready {
                    "running"
                } else if nodes.is_empty() || designated == Some(false) {
                    "waiting_for_designation"
                } else if !service.worker_running {
                    "inactive"
                } else if !synchronized {
                    "synchronizing"
                } else if signer_unavailable {
                    "signer_unavailable"
                } else if service.voting.is_some_and(|v| v.signing_error) {
                    "signing_error"
                } else if service
                    .voting
                    .is_some_and(|v| !v.synchronized || v.local_root.is_none())
                {
                    "synchronizing"
                } else {
                    "inactive"
                };
                worker = Some(service);
                let details = json!({
                    "designated": designated,
                    "designated_count": nodes.len(), "designation_height": designation_height,
                });
                (state, ready, details)
            }
            _ => ("running", true, json!({})),
        };
        Ok(RoleStatus {
            role,
            state,
            ready,
            observed_height: Some(height),
            details,
            initial_sync,
            worker,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_and_archive_require_an_exact_healthy_cursor() {
        let mut index = IndexerHealth {
            indexed_height: None,
            disabled: false,
            error_count: 0,
        };
        assert!(!current_index(None, 0));
        assert!(!current_index(Some(index), 0));
        index.indexed_height = Some(0);
        assert!(current_index(Some(index), 0));
        assert!(!current_index(Some(index), 1));
        index.indexed_height = Some(15);
        assert!(!current_index(Some(index), 14));
        assert!(current_index(Some(index), 15));
        assert!(!current_index(Some(index), 16));
        index.disabled = true;
        assert!(!current_index(Some(index), 15));
        index.disabled = false;
        index.error_count = 1;
        assert!(!current_index(Some(index), 15));
    }
}
