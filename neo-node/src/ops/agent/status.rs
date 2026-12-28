//! Read-only observations for a local operator. No RPC or Web listener is needed.

use crate::{
    config::NodeRole,
    consensus::{DbftConsensusController, DbftProgress, DbftRound},
    ops::{
        health::{HealthState, IndexerHealth, height_sample_age},
        role::{DesignatedWorker, RoleStatus, current_index},
    },
};
use anyhow::{Result, bail};
use neo_execution::ledger::validation::transaction_workers::{
    trial_worker_status, witness_worker_status,
};
use neo_execution::{LedgerContract, PolicyContract};
use neo_primitives::UInt256;
use neo_system::NeoSystem;
use neo_system::snapshot_history::SnapshotHistory;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::RwLock;

const NODE: &str = "neo_get_node_status";
const CONSENSUS: &str = "neo_get_consensus_status";
const SYNC: &str = "neo_get_sync_status";
const COUNT: &str = "neo_get_block_count";

const TOOLS: [(&str, &str); 4] = [
    (
        NODE,
        "Read the ledger tip, role readiness, Oracle or state voter activity, indexes, pool counts, witness and simulation load, local block VM activity, rebroadcast worker, consensus progress and recovery. Snapshot history describes import time only. Queued work does not prove delivery. Local execution does not prove confirmation.",
    ),
    (
        CONSENSUS,
        "Inspect local election and signing state, fresh dBFT votes and process recovery status. Restarts do not prove recovery. Never add votes across nodes or views.",
    ),
    (
        SYNC,
        "Read sync_progress for the sampled phase and estimated target. Compare the committed tip with headers, peer reports, state roots and index cursors. Snapshot history describes import time only.",
    ),
    (
        COUNT,
        "Read the local persisted block count including genesis.",
    ),
];

pub(super) fn supports(name: &str) -> bool {
    TOOLS.iter().any(|(tool, _)| *tool == name)
}

pub(super) fn catalog() -> Vec<Value> {
    TOOLS.into_iter().map(|(name, description)| json!({
        "name": name, "description": description,
        "inputSchema": {"type":"object","properties":{},"additionalProperties":false},
        "annotations": {"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}
    })).collect()
}

struct Tip {
    height: u32,
    hash: UInt256,
    timestamp: u64,
    interval: Option<u32>,
    snapshot_history: Option<SnapshotHistory>,
}

impl Tip {
    // The health sampler publishes height before timestamp. Read the actual
    // header and the effective interval from the same short-lived snapshot.
    fn read(system: &NeoSystem, with_history: bool) -> Option<Self> {
        let snap = system.try_read_snapshot().ok()?;
        let ledger = LedgerContract::new();
        let height = ledger.current_index(&snap).ok()?;
        let hash = ledger.current_hash(&snap).ok()?;
        let header = ledger.get_trimmed_block(&snap, &hash).ok()??.header;
        if header.index() != height || header.try_hash().ok()? != hash {
            return None;
        }
        // Match NeoSystem::time_per_block even at the Echidna boundary.
        let settings = system.settings();
        let interval = if settings.is_hardfork_enabled(neo_protocol::Hardfork::HfEchidna, height) {
            PolicyContract::rpc_milliseconds_per_block_cache(snap.data_cache(), settings)
        } else {
            Some(settings.milliseconds_per_block)
        };
        Some(Self {
            height,
            hash,
            timestamp: header.timestamp(),
            interval,
            snapshot_history: if with_history {
                SnapshotHistory::read_bound(&snap, settings.network, height)
                    .ok()
                    .flatten()
            } else {
                None
            },
        })
    }

    fn count(&self) -> u64 {
        u64::from(self.height) + 1
    }

    // The configured genesis timestamp can predate a private network by years.
    fn age_intervals(&self, now: u64) -> Option<u64> {
        if self.height == 0 {
            return None;
        }
        now.checked_sub(self.timestamp)?
            .checked_div(u64::from(self.interval?))
    }
}

fn sample_status(
    state: &HealthState,
    tip: u32,
    runtime: u32,
    now: Instant,
) -> (&'static str, Option<u128>) {
    let (age, fresh) = height_sample_age(state.height_sampled_at, now);
    let status = if age.is_none() {
        "unavailable"
    } else if !fresh {
        "stale"
    } else if state.current_height != tip || runtime != tip {
        "height_changed"
    } else {
        "fresh"
    };
    (status, age)
}

fn indexer(index: Option<IndexerHealth>, height: u32) -> Option<Value> {
    let i = index?;
    Some(json!({
        "disabled":i.disabled, "indexed_height":i.indexed_height, "error_count":i.error_count,
        "lag":i.indexed_height.and_then(|cursor| height.checked_sub(cursor)),
        "current":current_index(index, height)
    }))
}

// Keep new fields on Web or other role reports out of the tool response by default.
pub(super) fn project_role(status: &RoleStatus) -> Value {
    let raw = json!(status);
    let mut out = json!({
        "role":status.role, "state":status.state, "ready":status.ready,
        "observed_height":status.observed_height,
    });
    for name in [
        "registered",
        "committee",
        "committee_count",
        "validator_for_next_block",
        "validator_count",
        "dbft_running",
        "signing_height",
        "indexes_caught_up",
        "application_logs_height",
        "tokens_tracker_height",
        "designated",
        "designated_count",
        "designation_height",
    ] {
        if let Some(v) = raw
            .get(name)
            .filter(|v| v.is_boolean() || v.is_u64() || v.is_null())
        {
            out[name] = v.clone();
        }
    }
    // This pair belongs to one dBFT startup check. Never substitute the
    // independently sampled HTTP peer count or its readiness threshold.
    if matches!(status.role, NodeRole::Consensus | NodeRole::Candidate)
        && status.state == "waiting_for_round"
        && !status.ready
        && raw["dbft_running"] == true
        && raw["signing_height"].is_null()
        && let (Some(peers), Some(required)) = (
            raw["initial_sync_peers"].as_u64(),
            raw["min_sync_peers"].as_u64(),
        )
        && peers < required
    {
        out["initial_sync_peers"] = json!(peers);
        out["min_sync_peers"] = json!(required);
    }
    if raw.get("votes").is_some() {
        out["votes"] = json!(
            raw["votes"]
                .as_str()
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        );
    }
    if let Some(worker) = status.worker {
        project_worker(&mut out, &worker);
    }
    out
}

// Only typed counters, heights and flags belong in a machine read. Keep
// rejection text local and never forward arbitrary future service fields.
fn project_worker(out: &mut Value, worker: &DesignatedWorker) {
    out["worker_running"] = json!(worker.worker_running);
    out["service_active"] = json!(worker.service_active);
    out["required_signatures"] = json!(worker.required_signatures);
    if let Some(p) = worker.oracle {
        out["oracle"] = json!({
            "endpoints":p.endpoints, "in_flight":p.in_flight, "pending":p.pending,
            "submissions_received":p.submissions_received, "peer_acks":p.peer_acks,
            "peer_failures":p.peer_failures, "relay_queued":p.relay_queued,
            "relay_errors":p.relay_errors, "admitted":p.admitted, "already_known":p.already_known,
            "not_admitted":p.not_admitted, "retries_queued":p.retries_queued,
            "unconfirmed":p.unconfirmed,
        });
    }
    if let Some(v) = worker.voting {
        out["voting"] = json!({
            "active":v.active, "synchronized":v.synchronized, "local_root":v.local_root,
            "last_vote":v.last_vote, "last_announcement":v.last_announcement,
            "last_validated":v.last_validated, "pending":v.pending, "signing_error":v.signing_error,
        });
    }
}

type Advice = (&'static str, &'static str);

fn worker_advice(status: &RoleStatus) -> Option<Advice> {
    let worker = status.worker?;
    Some(match status.state {
        "waiting_for_designation" => (
            status.state,
            "Check the bound public key against the designated set at designation_height.",
        ),
        "signer_unavailable" | "signing_error" => (
            status.state,
            "Check the configured account and signer service before expecting new votes.",
        ),
        "synchronizing" => (
            status.state,
            "Review header catch-up, sync peers and the local state root before expecting signatures.",
        ),
        _ if !worker.worker_running => (
            "worker_inactive",
            "Check service startup and the current assignment. Check the signer before restarting.",
        ),
        _ if !status.ready => (
            "service_not_ready",
            "Check the current assignment, synchronization and signing account. A live worker may be paused.",
        ),
        _ if worker
            .oracle
            .is_some_and(|o| o.pending > 0 || o.unconfirmed > 0) =>
        {
            (
                "oracle_pending",
                "Compare response and local admission counters across samples. Peer acknowledgements cannot confirm a transaction.",
            )
        }
        _ if worker.voting.is_some_and(|v| v.pending > 0) => (
            "votes_pending",
            "Compare local, voted and validated root heights over time. Pending roots alone do not establish a quorum failure.",
        ),
        _ => return None,
    })
}

fn round_advice(p: &DbftProgress) -> Advice {
    if p.block_assembled {
        (
            "block_assembled",
            "Check the next persisted tip. Assembly alone does not confirm a block.",
        )
    } else if p.waiting_for_view
        && p.height_commits > 0
        && p.commits < p.quorum
        && p.change_view_votes.is_some_and(|votes| votes < p.quorum)
    {
        (
            "view_change_with_commits",
            "Compare validator heights and connectivity. Commit records can include earlier views and pending checks. Keep signing records.",
        )
    } else if p.proposal_rejected {
        (
            "proposal_rejected",
            "Check the local rejection reason before reviewing transactions.",
        )
    } else if p.waiting_for_view {
        (
            "waiting_for_view",
            "Compare views and change-view votes on the same height.",
        )
    } else if !p.proposal_received {
        (
            "waiting_for_proposal",
            "Check the primary and peer connectivity if the same round persists.",
        )
    } else if p.missing_transactions.is_some_and(|n| n > 0) {
        (
            "missing_transactions",
            "Watch the missing count and check transaction synchronization if it persists.",
        )
    } else if p.commits > 0 {
        (
            "commit",
            "Compare current-view commits with quorum. Committed validators may wait for recovery.",
        )
    } else {
        (
            "prepare",
            "Watch preparations and commits in this view. Seats seen at this height do not prove quorum.",
        )
    }
}

fn consensus_advice(state: &'static str, round: Option<&DbftProgress>) -> Advice {
    match state {
        "validating" => round.map_or(
            (
                "round_unavailable",
                "Retry for a fresh round before interpreting votes.",
            ),
            round_advice,
        ),
        "observer" | "elected_observer" => (
            state,
            "This role observes elections without signing. Check the active role configuration.",
        ),
        "standby" => (
            "standby",
            "Check registration, votes and the next validator set. Standby does not sign.",
        ),
        "signer_unavailable" => (
            "signer_unavailable",
            "Check the configured signer and its availability for this seat.",
        ),
        "stopped" => ("stopped", "Check local dBFT startup and signer readiness."),
        "waiting_for_round" => (
            "waiting_for_round",
            "Check header catch-up, minimum sync peers and the next signing height.",
        ),
        _ => (
            "not_configured",
            "Check whether this node is configured for dBFT or election monitoring.",
        ),
    }
}

// Legacy profiles can run dBFT without a named role. Do not invent an
// election result or a configured identity from the presence of the task.
fn unnamed_round(
    controller: Option<&DbftConsensusController>,
    tip: u32,
) -> (&'static str, Option<DbftProgress>) {
    let Some(controller) = controller else {
        return ("not_configured", None);
    };
    let round = controller.round_at(tip);
    let state = match round {
        None => "stopped",
        Some(DbftRound::Standby(_)) => "standby",
        Some(DbftRound::SignerUnavailable(_)) => "signer_unavailable",
        Some(DbftRound::Waiting | DbftRound::InitialSyncPeers { .. }) => "waiting_for_round",
        Some(DbftRound::Validating { .. }) => "validating",
    };
    (state, round.and_then(|r| r.progress(Instant::now())))
}

fn usable_round(p: &DbftProgress, tip: u32, signing: Option<u64>) -> bool {
    p.quorum > 0 && tip.checked_add(1) == Some(p.height) && signing == Some(u64::from(p.height))
}

fn consensus_status(
    out: &mut Value,
    controller: Option<&DbftConsensusController>,
    tip: u32,
    named_validator: bool,
    live: Option<&(RoleStatus, Option<DbftProgress>)>,
    at_tip: bool,
) -> Advice {
    let (phase, progress) = if !at_tip {
        ("unavailable", None)
    } else if named_validator {
        live.map_or(("unavailable", None), |(r, p)| {
            let signing = out["role_status"]["signing_height"].as_u64();
            let round =
                p.filter(|p| r.ready && r.state == "validating" && usable_round(p, tip, signing));
            (r.state, round)
        })
    } else {
        unnamed_round(controller, tip)
    };
    out["dbft_state"] = json!(phase);
    out["consensus"] = json!(progress);
    if phase == "waiting_for_round" && out["role_status"]["initial_sync_peers"].is_u64() {
        return (
            "initial_sync_peers",
            "Check configured seeds and P2P reachability. dBFT retries initial sync automatically once enough peers are connected.",
        );
    }
    consensus_advice(phase, progress.as_ref())
}

fn index_status(
    out: &mut Value,
    system: &NeoSystem,
    state: &HealthState,
    height: u32,
    fresh: bool,
) {
    let (local, validated) = system
        .state_store_typed()
        .ok()
        .flatten()
        .map_or((None, None), |store| store.root_indices());
    out["state_local_root_index"] = json!(local);
    out["state_validated_root_index"] = json!(validated);
    out["state_lag"] = json!(local.zip(validated).and_then(|(l, v)| l.checked_sub(v)));
    out["indexers"] = if fresh {
        json!({
            "application_logs": indexer(state.application_logs, height),
            "tokens_tracker": indexer(state.tokens_tracker, height)
        })
    } else {
        Value::Null
    };
}

fn sampling_advice(state: &HealthState, sample: &str) -> Option<Advice> {
    if state.fatal_error {
        Some((
            "fatal_error",
            "Check the supervised task failures on this node.",
        ))
    } else if state.is_shutting_down {
        Some(("shutting_down", "Wait for shutdown to finish."))
    } else if state.is_draining {
        Some(("draining", "Check the local maintenance window."))
    } else {
        match sample {
            "fresh" => None,
            "height_changed" => Some((
                "height_changed",
                "Retry after the next sample to align the role and committed height.",
            )),
            "stale" => Some((
                "sample_stale",
                "Check the local health sampler before interpreting role readiness.",
            )),
            _ => Some((
                "sample_unavailable",
                "Wait for the first local health sample.",
            )),
        }
    }
}

pub(super) async fn call(
    system: &Arc<NeoSystem>,
    health: &Arc<RwLock<HealthState>>,
    name: &str,
) -> Result<Value> {
    if !supports(name) {
        bail!("Unknown status tool");
    }
    // Query the local peer table only on the dedicated sync request. A
    // failed read is unknown, not an empty peer set. Retain only heights.
    let peers = if name == SYNC {
        tokio::time::timeout(Duration::from_millis(500), system.remote_node_snapshots())
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .map(|peers| {
                peers
                    .into_iter()
                    .map(|p| p.last_block_index)
                    .collect::<Vec<_>>()
            })
    } else {
        None
    };
    let reader = system.clone();
    let with_history = matches!(name, NODE | SYNC);
    let Some(tip) = tokio::task::spawn_blocking(move || Tip::read(&reader, with_history))
        .await
        .ok()
        .flatten()
    else {
        bail!("Ledger tip unavailable. Retry the local read.");
    };
    if name == COUNT {
        return Ok(json!({"block_count":tip.count()}));
    }

    // The indexer role and the sampled cursors are published under one
    // health lock. Release it before asking the consensus actor for a round.
    let (state, cached) = {
        let state = health.read().await;
        (state.clone(), state.role.as_ref().map(|m| m.status()))
    };
    let role = cached.as_ref().map(|status| status.role);
    let named_validator = matches!(role, Some(NodeRole::Consensus | NodeRole::Candidate));
    let observation = if named_validator {
        state.role.as_ref().map(|m| m.live_status())
    } else {
        cached.map(|s| (s, None))
    };
    let (sample, age) = sample_status(
        &state,
        tip.height,
        system.current_block_index(),
        Instant::now(),
    );
    let fresh = sample == "fresh";
    let context = system.context();
    let header = context.observed_header_height();
    let lag = header.saturating_sub(tip.height);
    let fast_sync = context.is_fast_sync_mode();
    let now = neo_primitives::time_provider::unix_millis();
    let live = observation.filter(|(r, _)| fresh && r.observed_height == Some(tip.height));
    let status = live.as_ref().map(|(r, _)| project_role(r));
    let mut out = json!({
        "node_version":env!("CARGO_PKG_VERSION"), "network_magic":system.settings().network,
        "observed_at_unix_ms":now, "current_height":tip.height, "block_count":tip.count(),
        "tip_hash":tip.hash.to_string(), "block_time_ms":tip.interval,
        "latest_block_time_ms":tip.timestamp, "block_age_intervals":tip.age_intervals(now),
        "block_age_secs":now.saturating_sub(tip.timestamp)/1000,
        "clock_skew_future_secs":tip.timestamp.saturating_sub(now)/1000,
        "header_height":header, "header_lag":lag, "fast_sync":fast_sync,
        "sample_status":sample, "sample_age_ms":age,
        "peer_count":fresh.then_some(state.peer_count),
        "draining":state.is_draining, "shutting_down":state.is_shutting_down, "fatal_error":state.fatal_error,
        "readiness_paused":state.paused(Instant::now()).is_some(),
        "role":role, "role_status":status,
    });
    if name == NODE {
        // Both pools are process-wide. Their counters need no transaction
        // lookup and remain available when the mempool lock is busy.
        if fresh {
            out["witness_workers"] = json!(witness_worker_status());
            out["trial_workers"] = json!(trial_worker_status());
            // Speculative work and replay can refer to a different block.
            // Keep this observation separate from the tip and transaction status.
            if let Some(activity) = system.execution_stats().block_vm_activity() {
                out["block_vm_activity"] = json!(activity);
            }
        }
        let counts = system
            .mempool()
            .try_lock()
            .map(|p| (p.verified_count(), p.unverified_count(), p.capacity));
        out["mempool_verified"] = json!(counts.map(|c| c.0));
        out["mempool_unverified"] = json!(counts.map(|c| c.1));
        out["mempool_capacity"] = json!(counts.map(|c| c.2));
        out["local_rebroadcast"] = crate::startup::rebroadcast::LocalRebroadcast::observe(
            state.local_rebroadcast.as_deref(),
            system,
        );
    }
    if name != CONSENSUS {
        // Import facts are bound to the ledger snapshot above, independently
        // of the health sampler's observations of live indexers.
        out["snapshot_history"] = json!(tip.snapshot_history);
        out["sync_progress"] = json!(crate::sync::progress::SyncProgress::of(system).snapshot());
        index_status(&mut out, system, &state, tip.height, fresh);
    }
    if name == SYNC {
        let maximum = peers.as_ref().and_then(|p| p.iter().copied().max());
        out["peer_count"] = json!(peers.as_ref().map(Vec::len));
        out["max_peer_height"] = json!(maximum);
        out["peers_ahead"] = json!(
            peers
                .as_ref()
                .map(|p| p.iter().filter(|&&h| h > tip.height).count())
        );
        out["peer_gap_blocks"] = json!(maximum.map(|h| h.saturating_sub(tip.height)));
    }

    let mut advice = sampling_advice(&state, sample);
    if advice.is_none() {
        advice = if fast_sync {
            Some((
                "fast_sync",
                "Track persisted height while fast sync is active.",
            ))
        } else if lag > 0 {
            Some((
                "headers_ahead",
                "Compare header lag across samples and check block downloads.",
            ))
        } else if role.is_some() && live.is_none() {
            Some((
                "role_pending",
                "Retry for a role observation at the committed height.",
            ))
        } else {
            None
        };
    }
    if name != SYNC {
        // Keep process counters off the public health response and outside
        // role_status. Recovery can advance without changing a validator seat.
        let controller = system
            .get_service::<DbftConsensusController>()
            .ok()
            .flatten();
        if fresh && let Some(recovery) = controller.as_ref().and_then(|c| c.recovery_status()) {
            out["consensus_recovery"] = json!(recovery);
        }
        let round = consensus_status(
            &mut out,
            controller.as_deref(),
            tip.height,
            named_validator,
            live.as_ref(),
            fresh && !fast_sync && lag == 0,
        );
        if name == CONSENSUS || round.0 != "not_configured" {
            advice.get_or_insert(round);
        }
    }
    if name == NODE && advice.is_none() {
        advice = live.as_ref().and_then(|(role, _)| worker_advice(role));
    }
    let (reason, next) = advice.unwrap_or_else(|| {
        if name == SYNC && peers.is_none() {
            ("peer_sample_unavailable", "Retry the local peer observation before comparing heights.")
        } else if peers.as_ref().is_some_and(Vec::is_empty) {
            ("no_connected_peers", "Check the expected topology. An isolated single-validator network can run without peers.")
        } else if out["peers_ahead"].as_u64().is_some_and(|n| n > 0) {
            ("peers_ahead", "Compare several peer reports with the next local header sample.")
        } else if out["role_status"]["state"] == "indexing" {
            ("indexing", "Check both index cursors, disabled flags and error counts against the committed height.")
        } else {
            ("local_tip", "Compare successive committed heights and block times with independent nodes on the same network.")
        }
    });
    out["reason"] = json!(reason);
    out["next_check"] = json!(next);
    Ok(out)
}

#[cfg(test)]
mod tests;
