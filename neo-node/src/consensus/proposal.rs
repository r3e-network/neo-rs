use super::*;

use super::policy::{
    build_proposal_policy, conflicts_with_context_indexed, extend_conflict_hashes,
    extract_signature, signer_accounts,
};
use super::recovery::apply_proposal_verdict;

use neo_consensus::{
    BlockLimitVerdict, ChangeViewReason, CommitEgressGuard, ConsensusPayload,
    ProposalCandidateSource, ProposalTransactionCheck, ProposalTransactionVerdict, RejectionCause,
    TransactionSummary, TransactionSummarySource, VerificationOutcome,
};
use neo_cryptography::MerkleTree;
use neo_execution::LedgerContract;
use neo_execution::ledger::{
    DEFAULT_MEMPOOL_WITNESS_TIMEOUT, TransactionVerificationContext,
    verify_transaction_state_dependent_classified_refs_with_gate,
    verify_transaction_state_dependent_preverified_refs_with_gate,
    verify_transaction_state_independent_classified_inline,
};
use neo_p2p::p2p::payloads::{InvPayload, inv_payload::MAX_HASHES_COUNT};
use neo_primitives::codec::Serializable;
use neo_primitives::{InventoryType, TransactionRemovalReason, VerifyResult};
use neo_protocol::payloads::extensible::Extensible as ExtensiblePayload;
use neo_protocol::payloads::{Block, Header, Witness};
use neo_storage::persistence::StoreCache;
use neo_system::mempool::tx_firewall::WitnessPhase;
use neo_vm::ScriptBuilder;
use parking_lot::Mutex;
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

#[cfg(test)]
mod tests;

// Exercise local queue pressure at the custom-witness boundary without
// saturating a shared worker pool or changing any standard witness checks.
#[cfg(test)]
const WITNESS_GATE: Option<&dyn Fn() -> Result<(), VerifyResult>> = Some(&tests::witness_gate);
#[cfg(not(test))]
const WITNESS_GATE: Option<&dyn Fn() -> Result<(), VerifyResult>> = None;

// BroadcastRestartTasks cancels outstanding requests for these hashes. Allow
// neo-p2p's 60s inventory timeout and one maintenance tick before reissuing.
const INVENTORY_RETRY_DELAY: Duration = Duration::from_secs(61);
const MAX_FETCH_ATTEMPTS: u8 = 4;

pub(super) struct ProposalFetch {
    attempts: u8,
    retry_at: tokio::time::Instant,
}

// A local read failure is not a proposal verdict.
fn proposal_read<T>(result: neo_execution::error::CoreResult<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            static LAST_WARNING: Mutex<Option<Instant>> = Mutex::new(None);
            let mut last = LAST_WARNING.lock();
            if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
                *last = Some(Instant::now());
                drop(last);
                warn!(target: "neo::consensus", %error, "ledger snapshot unavailable; deferring proposal checks");
            }
            None
        }
    }
}

// Even on a cache hit, pin the actual parent of this round. Snapshot acquisition
// can complete after the ledger or the actor has moved on.
pub(super) fn proposal_snapshot(
    system: &neo_system::NeoSystem,
    (block_index, prev_hash): (u32, UInt256),
) -> Option<StoreCache> {
    proposal_read(system.try_read_snapshot().and_then(|cache| {
        let ledger = LedgerContract::new();
        if ledger.current_index(&cache)?.checked_add(1) != Some(block_index)
            || ledger.current_hash(&cache)? != prev_hash
        {
            return Err(neo_execution::error::CoreError::invalid_operation(
                "snapshot does not match the proposal parent",
            ));
        }
        Ok(cache)
    }))
}

/// Node adapter for [`ProposalCandidateSource`].
///
/// Owns the concrete mempool/TEE ordering (the consensus crate only sees
/// transaction summaries) and remembers the transactions it handed out so the
/// actor can rebuild the selected block by hash.
///
/// `pub(super)` reaches the sibling `tests` module, which exercises the
/// fail-closed TEE ordering directly.
pub(super) struct MempoolCandidateSource {
    system: Arc<neo_system::NeoSystem>,
    store_cache: StoreCache,
    max_traceable_blocks: u32,
    by_hash: HashMap<UInt256, Arc<Transaction>>,
    verification_deferred: bool,
    ledger_read_failed: bool,
}

impl MempoolCandidateSource {
    fn new(system: Arc<neo_system::NeoSystem>, round: (u32, UInt256)) -> Option<Self> {
        let store_cache = proposal_snapshot(&system, round)?;
        let max_traceable_blocks = proposal_read(system.max_traceable_blocks_at(&store_cache))?;
        Some(Self {
            system,
            store_cache,
            max_traceable_blocks,
            by_hash: HashMap::new(),
            verification_deferred: false,
            ledger_read_failed: false,
        })
    }

    fn transaction(&self, hash: &UInt256) -> Option<Arc<Transaction>> {
        self.by_hash.get(hash).cloned()
    }

    fn ordered_transactions(&mut self, limit: usize) -> Vec<(Arc<Transaction>, bool)> {
        if limit == 0 {
            return Vec::new();
        }

        let pool = self.system.mempool();

        // Privacy mode (strictly opt-in): the active TEE runtime has content
        // encryption enabled. Resolve pending ciphertexts through the TEE
        // decrypt state machine first — only Encrypted→Resolved entries enter
        // the candidate ordering; Rejected entries fail closed and are logged
        // and counted instead. The TEE ordered hash table is then intersected
        // with the local isolation view before any candidate can be proposed.
        #[cfg(feature = "tee")]
        if let Some(runtime) = crate::keystore::tee_integration::active_runtime()
            && runtime.privacy_enabled()
        {
            let summary = runtime.mempool.resolve_pending();
            if summary.rejected > 0 {
                warn!(
                    target: "neo::consensus",
                    rejected = summary.rejected,
                    "privacy mode: rejected encrypted mempool entries are excluded from proposal candidates"
                );
            }
            return Self::tee_ordered_candidates(
                &runtime,
                &pool,
                self.system.tx_firewall(),
                self.system.current_block_index(),
                limit,
            );
        }

        #[cfg(any(feature = "ai-diagnostics", feature = "tee"))]
        {
            let mut pool_guard = pool.lock();
            let txs = if pool_guard.is_automatic_quarantine_enabled() {
                pool_guard.local_proposal_transactions(limit, ConsensusActor::current_time_ms())
            } else {
                pool_guard.get_sorted_verified_transactions(limit)
            };
            txs.into_iter().map(|tx| (tx, true)).collect()
        }
        #[cfg(not(any(feature = "ai-diagnostics", feature = "tee")))]
        {
            let pool_guard = pool.lock();
            pool_guard
                .get_sorted_verified_transactions(limit)
                .into_iter()
                .map(|tx| (tx, true))
                .collect()
        }
    }

    /// TEE ordered hash table intersected with the bounded local-only
    /// isolation view, plus resolved encrypted-intake transactions that were
    /// never placed in the public plaintext mempool.
    #[cfg(feature = "tee")]
    pub(super) fn tee_ordered_candidates(
        runtime: &crate::keystore::tee_integration::TeeRuntime,
        pool: &std::sync::Arc<Mutex<neo_system::mempool::MemoryPool>>,
        firewall: &neo_system::mempool::TxAnomalyFirewall,
        current_height: u32,
        limit: usize,
    ) -> Vec<(Arc<Transaction>, bool)> {
        let scan = limit.saturating_mul(4).max(limit);
        let resolved_entries = runtime.mempool.get_ordered_transactions(scan);
        let mut pool_guard = pool.lock();
        let now_ms = ConsensusActor::current_time_ms();
        let locally_allowed = pool_guard.local_proposal_transactions(scan, now_ms);

        let mut verified_by_hash = HashMap::new();
        for tx in &locally_allowed {
            verified_by_hash.insert(tx.hash(), Arc::clone(tx));
        }

        let mut candidates = Vec::with_capacity(limit);
        let mut seen = HashSet::with_capacity(limit.saturating_mul(2));

        for (hash_bytes, resolved_bytes) in resolved_entries {
            if candidates.len() >= limit {
                break;
            }

            let Ok(hash) = UInt256::from_bytes(&hash_bytes) else {
                continue;
            };
            if let Some(tx) = verified_by_hash.get(&hash) {
                if seen.insert(tx.hash()) {
                    candidates.push((Arc::clone(tx), true));
                }
                continue;
            }

            // A short operator hold can expire after removing the public
            // entry while its automatic quarantine is still active.
            if pool_guard.contains_key(&hash) || pool_guard.has_live_quarantine(&hash, now_ms) {
                continue;
            }
            let Ok(tx) = Transaction::from_bytes(&resolved_bytes) else {
                let _ = runtime
                    .mempool
                    .remove_resolved_if_unchanged(&hash_bytes, &resolved_bytes);
                continue;
            };
            if tx.hash() != hash || tx.valid_until_block() <= current_height {
                let _ = runtime
                    .mempool
                    .remove_resolved_if_unchanged(&hash_bytes, &resolved_bytes);
                continue;
            }
            if firewall.check_transaction(&tx, now_ms).is_some() {
                continue;
            }
            if seen.insert(hash) {
                candidates.push((Arc::new(tx), false));
            }
        }

        if candidates.len() < limit {
            for tx in locally_allowed {
                let tx_hash = tx.hash();
                if seen.insert(tx_hash) {
                    candidates.push((tx, true));
                }
                if candidates.len() >= limit {
                    break;
                }
            }
        }

        candidates
    }
}

impl TransactionSummarySource for MempoolCandidateSource {
    fn transaction_summary(&self, hash: &UInt256) -> Option<TransactionSummary> {
        self.by_hash
            .get(hash)
            .map(|tx| TransactionSummary::new(tx.hash(), tx.size(), tx.system_fee()))
    }
}

/// Maximum wall-clock budget for assembling our own dBFT primary proposal block.
/// Excess slow candidates are dropped from this round's proposal instead of risking `ChangeView`.
const PROPOSAL_BUILD_TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(400);
// Leave scheduling headroom in addition to the selection budget. Short
// rounds without this much time use normal on-demand selection.
pub(super) const PREPARATION_LEAD: std::time::Duration =
    PROPOSAL_BUILD_TIME_BUDGET.saturating_add(std::time::Duration::from_millis(100));

enum TemplateUse {
    Prewarm,
    Dispatch,
}

fn evict_reviewed(
    pool: &mut neo_system::mempool::MemoryPool,
    tx: &Transaction,
    reason: TransactionRemovalReason,
) {
    let hash = tx.hash();
    if pool
        .try_get_with_verified(&hash)
        .is_some_and(|(current, _)| current.witnesses() == tx.witnesses())
    {
        pool.evict_transaction(&hash, reason);
    }
}

// Locally timed work stays separate from canonical block verification.
// Non-pool and unverified candidates need the complete state-independent
// pass (including standard witnesses) before running custom witnesses.
fn verify_candidate(
    tx: &Transaction,
    settings: &neo_protocol::ProtocolSettings,
    snapshot: &neo_storage::persistence::PersistenceDataCache,
    context: &TransactionVerificationContext,
    deadline: Instant,
) -> VerifyResult {
    let classified = match verify_transaction_state_independent_classified_inline(tx, settings) {
        Ok(classified) => classified,
        Err(result) => return result,
    };
    verify_transaction_state_dependent_classified_refs_with_gate(
        tx,
        settings,
        snapshot,
        None,
        Some(classified.as_slice()),
        None,
        Some(context),
        &[],
        Some(deadline),
        WITNESS_GATE,
    )
}

impl ProposalCandidateSource for MempoolCandidateSource {
    fn proposal_candidate_hashes(&mut self, limit: usize) -> Vec<UInt256> {
        self.collect_candidate_hashes(limit, Instant::now)
    }
}

impl MempoolCandidateSource {
    fn collect_candidate_hashes(
        &mut self,
        limit: usize,
        mut clock: impl FnMut() -> Instant,
    ) -> Vec<UInt256> {
        let deadline = clock() + PROPOSAL_BUILD_TIME_BUDGET;
        self.verification_deferred = false;
        let transactions = self.ordered_transactions(limit);
        let snapshot = self.store_cache.data_cache();
        let settings = self.system.settings();
        let mut kept = Vec::with_capacity(transactions.len());
        let mut hashes = Vec::with_capacity(transactions.len());
        let mut unscored_evictions = Vec::new();
        let mut witness_failures = Vec::new();
        #[cfg(feature = "tee")]
        let mut evicted_tee = Vec::new();
        let mut dropped_slow = 0usize;
        let firewall = self.system.tx_firewall();
        let now_unix_ms = ConsensusActor::current_time_ms();

        let ledger = LedgerContract::new();
        let mut verification_context = TransactionVerificationContext::new();
        let mut accepted_hashes: HashSet<UInt256> = HashSet::new();
        let mut accepted_conflicts: HashSet<UInt256> = HashSet::new();
        let total = transactions.len();
        let ledger_current_index = if total == 0 {
            0
        } else {
            let Some(current) = proposal_read(ledger.current_index(snapshot)) else {
                self.ledger_read_failed = true;
                return Vec::new();
            };
            current
        };
        for (idx, (tx, in_public_pool_verified)) in transactions.into_iter().enumerate() {
            let now = clock();
            if now >= deadline {
                dropped_slow += total - idx;
                break;
            }
            let tx_hash = tx.hash();
            if let Some(rule) = firewall.check_transaction(tx.as_ref(), now_unix_ms) {
                // Enforcing an existing rule provides no new evidence about
                // the witness or the application script.
                let reason = if rule.admission_result() == VerifyResult::UnableToVerify {
                    TransactionRemovalReason::CapacityExceeded
                } else {
                    TransactionRemovalReason::NoLongerValid
                };
                unscored_evictions.push((tx, reason));
                dropped_slow += 1;
                continue;
            }

            // Reject already-persisted, ledger-conflicting, or intra-proposal
            // conflicting transactions before proposing them (essential for
            // sealed TEE privacy candidates that bypassed public mempool admission).
            let Some(presence) = proposal_read(ledger.check_transaction_presence_for_signers(
                snapshot,
                &tx_hash,
                tx.signers().iter().map(|signer| &signer.account),
                ledger_current_index,
                self.max_traceable_blocks,
            )) else {
                self.ledger_read_failed = true;
                break;
            };
            let unavailable_on_ledger =
                !matches!(presence, neo_execution::TransactionPresence::Absent);
            let conflicts_with_accepted = super::policy::conflicts_with_context_indexed(
                tx.as_ref(),
                &accepted_hashes,
                &accepted_conflicts,
            );
            if unavailable_on_ledger || conflicts_with_accepted {
                if in_public_pool_verified {
                    unscored_evictions.push((tx, TransactionRemovalReason::NoLongerValid));
                } else {
                    #[cfg(feature = "tee")]
                    evicted_tee.push(tx);
                }
                dropped_slow += 1;
                continue;
            }

            if !in_public_pool_verified {
                // Full deterministic validation (including standard ECDSA witness
                // verification, ValidUntilBlock, fees, and sender balance via
                // `verification_context`) for candidates not pre-verified by the
                // public mempool (e.g. sealed TEE privacy transactions).
                let full_deadline = clock() + DEFAULT_MEMPOOL_WITNESS_TIMEOUT;
                let res = verify_candidate(
                    &tx,
                    settings,
                    snapshot,
                    &verification_context,
                    deadline.min(full_deadline),
                );
                if res == VerifyResult::UnableToVerify {
                    // A busy verifier has no verdict on a sealed candidate.
                    self.verification_deferred = true;
                    continue;
                }
                if res != VerifyResult::Succeed {
                    let timeout = res == VerifyResult::LocalFailure;
                    if timeout && full_deadline <= deadline {
                        firewall.record_witness_timeout(
                            &tx,
                            WitnessPhase::Proposal,
                            ConsensusActor::current_time_ms(),
                        );
                    }
                    #[cfg(feature = "tee")]
                    if !timeout || full_deadline <= deadline {
                        evicted_tee.push(tx);
                    }
                    dropped_slow += 1;
                    continue;
                }
            } else {
                if !verification_context.check_transaction(tx.as_ref(), &[], snapshot) {
                    dropped_slow += 1;
                    continue;
                }
                let has_non_standard_witness =
                    tx.signers().iter().zip(tx.witnesses().iter()).any(|(s, w)| {
                        matches!(
                            neo_execution::ledger::validation::classify_standard_witness(&s.account, w),
                            Ok(neo_execution::ledger::validation::StandardWitnessVerification::NonStandard)
                                | Err(_)
                        )
                    });
                if has_non_standard_witness {
                    let full_deadline = clock() + DEFAULT_MEMPOOL_WITNESS_TIMEOUT;
                    let res = verify_transaction_state_dependent_preverified_refs_with_gate(
                        tx.as_ref(),
                        settings,
                        snapshot,
                        None,
                        &[],
                        Some(deadline.min(full_deadline)),
                        WITNESS_GATE,
                    );
                    if res == VerifyResult::UnableToVerify {
                        self.verification_deferred = true;
                        continue;
                    }
                    if res != VerifyResult::Succeed {
                        if res == VerifyResult::LocalFailure {
                            // A short proposal tail says nothing about the transaction.
                            // After a full local budget, free the slot so the same
                            // candidate cannot consume every subsequent proposal.
                            if full_deadline <= deadline {
                                firewall.record_witness_timeout(
                                    &tx,
                                    WitnessPhase::Proposal,
                                    ConsensusActor::current_time_ms(),
                                );
                                unscored_evictions
                                    .push((tx, TransactionRemovalReason::CapacityExceeded));
                            }
                        } else {
                            witness_failures.push(tx);
                        }
                        dropped_slow += 1;
                        continue;
                    }
                }
            }
            accepted_hashes.insert(tx_hash);
            extend_conflict_hashes(tx.as_ref(), &mut accepted_conflicts);
            verification_context.add_transaction(tx.as_ref());
            hashes.push(tx_hash);
            kept.push((tx_hash, tx));
        }

        if self.ledger_read_failed {
            // A failed snapshot invalidates the entire selection. Only finish
            // isolations already recorded independently of that snapshot.
            let now = ConsensusActor::current_time_ms();
            let isolated = |tx: &Arc<Transaction>| {
                firewall
                    .inspect_transaction(tx, now)
                    .is_some_and(|rule| rule.admission_result() == VerifyResult::UnableToVerify)
            };
            unscored_evictions.retain(|(tx, _)| isolated(tx));
            witness_failures.clear();
            #[cfg(feature = "tee")]
            evicted_tee.retain(isolated);
        }

        if !unscored_evictions.is_empty() || !witness_failures.is_empty() {
            let mempool = self.system.mempool();
            let mut pool = mempool.lock();
            // The pool was unlocked for VM work. The reviewed encoding might
            // already have been replaced by a different witness for the same ID.
            for (tx, reason) in unscored_evictions {
                evict_reviewed(&mut pool, &tx, reason);
            }
            for tx in witness_failures {
                evict_reviewed(&mut pool, &tx, TransactionRemovalReason::NoLongerValid);
                let script_hash = neo_system::mempool::script_sha256(tx.script());
                let _ = firewall.record_script_anomaly_strike(
                    script_hash,
                    "proposal_witness_failure",
                    now_unix_ms,
                    2,
                );
            }
        }
        #[cfg(feature = "tee")]
        if !evicted_tee.is_empty()
            && let Some(runtime) = crate::keystore::tee_integration::active_runtime()
            && runtime.privacy_enabled()
        {
            for tx in evicted_tee {
                if let Ok(bytes) = tx.try_to_bytes() {
                    let _ = runtime
                        .mempool
                        .remove_resolved_if_unchanged(&tx.hash().to_array(), &bytes);
                }
            }
        }

        if self.ledger_read_failed {
            self.by_hash.clear();
            return Vec::new();
        }
        if dropped_slow > 0 {
            warn!(
                target: "neo::consensus",
                dropped_slow,
                kept = hashes.len(),
                budget_ms = PROPOSAL_BUILD_TIME_BUDGET.as_millis() as u64,
                "primary proposal omitted candidates during validation or budget checks"
            );
        }
        self.by_hash = kept.into_iter().collect();
        hashes
    }
}

impl ConsensusActor {
    pub(super) fn authorize_consensus_payload(&self, payload: &ConsensusPayload) -> bool {
        let authorized = CommitEgressGuard::authorize_payload(payload, self.my_index, self);
        if !authorized {
            error!(target: "neo", validator = payload.validator_index, "local Commit persistence authorization failed; withholding broadcast");
        }
        authorized
    }

    pub(super) fn build_extensible_payload(
        &self,
        payload: &ConsensusPayload,
    ) -> Option<ExtensiblePayload> {
        let validator = self
            .validators
            .get(payload.validator_index as usize)?
            .clone();
        let sender = Contract::create_signature_contract(validator.clone()).script_hash();
        let signature = payload.witness.clone();
        let mut builder = ScriptBuilder::new();
        builder.emit_push(&signature);
        let invocation = builder.to_array();
        let verification = Contract::create_signature_redeem_script(validator);
        let witness = Witness::new_with_scripts(invocation, verification);

        let mut extensible = ExtensiblePayload::new();
        extensible.category = "dBFT".to_string();
        extensible.valid_block_start = 0;
        extensible.valid_block_end = payload.block_index;
        extensible.sender = sender;
        extensible.data = payload.to_message_bytes();
        extensible.witness = witness;
        Some(extensible)
    }

    fn is_tee_privacy_active() -> bool {
        #[cfg(feature = "tee")]
        {
            crate::keystore::tee_integration::active_runtime().is_some_and(|r| r.privacy_enabled())
        }
        #[cfg(not(feature = "tee"))]
        {
            false
        }
    }

    fn proposal_round(&self) -> Option<(u32, UInt256)> {
        let ctx = self.service.as_ref()?.context();
        (self.current_block_index == Some(ctx.block_index)
            && self.current_prev_hash == Some(ctx.prev_hash)
            && self.current_view == ctx.view_number)
            .then_some((ctx.block_index, ctx.prev_hash))
    }

    // Consume a prepared template at most once. Recheck the parent against
    // a pinned ledger snapshot even when the mempool revisions match.
    fn take_or_build_template(
        &mut self,
        max_count: usize,
        rejected: HashSet<UInt256>,
        purpose: TemplateUse,
    ) -> Option<CandidateBlockTemplate> {
        let prepared = self.candidate_template.take();
        let round = self.proposal_round()?;
        let mut source = MempoolCandidateSource::new(self.system.clone(), round)?;
        let (verified_revision, quarantine_revision) = {
            let pool = self.system.mempool();
            let guard = pool.lock();
            (guard.verified_revision(), guard.quarantine_revision())
        };
        let firewall_revision = self.system.tx_firewall().revision();

        if let Some(mut template) = prepared
            && !Self::is_tee_privacy_active()
        {
            if template.matches(
                round,
                verified_revision,
                quarantine_revision,
                firewall_revision,
                max_count,
                &rejected,
            ) {
                return Some(template);
            }
            // A full, unfiltered prefix survives tail churn only if the witnesses
            // still match. Replacing them can leave the hash and order intact.
            if template.matches_meta_without_revision(
                round,
                quarantine_revision,
                firewall_revision,
                max_count,
                &rejected,
            ) && self
                .system
                .mempool()
                .lock()
                .top_verified_transactions_match(&template.hashes, |hash, current| {
                    template
                        .transactions
                        .get(hash)
                        .is_some_and(|cached| cached.witnesses() == current.witnesses())
                })
            {
                template.verified_revision = verified_revision;
                return Some(template);
            }
        }

        let policy = build_proposal_policy(
            &self.system,
            &self.settings,
            &self.validators,
            self.carries_verification_script,
        );
        // Skip transactions already rejected by >F validators; re-proposing
        // them only burns views (C# InvalidTransactions).
        let selection = policy.select_from(&mut source, max_count, &rejected);
        // A busy witness worker can recover without a change in pool revisions.
        // Never retain a partial selection for a future dispatch.
        if source.ledger_read_failed
            || (source.verification_deferred && matches!(purpose, TemplateUse::Prewarm))
        {
            return None;
        }
        if selection.skipped_rejected > 0 {
            debug!(
                target: "neo::consensus",
                skipped_rejected = selection.skipped_rejected,
                "proposal selection skipped validator-rejected transactions"
            );
        }

        let hashes = selection.hashes();
        let transactions: HashMap<UInt256, Transaction> = hashes
            .iter()
            .filter_map(|hash| source.transaction(hash).map(|tx| (*hash, (*tx).clone())))
            .collect();

        let (block_index, prev_hash) = round;
        Some(CandidateBlockTemplate {
            block_index,
            prev_hash,
            verified_revision,
            quarantine_revision,
            firewall_revision,
            max_count,
            rejected_hashes: rejected,
            hashes,
            transactions,
        })
    }

    fn active_primary(&self) -> bool {
        let Some(service) = &self.service else {
            return false;
        };
        let ctx = service.context();
        service.is_running()
            && ctx.is_primary()
            && !ctx.prepare_request_received
            && !ctx.has_sent_commit()
            && !ctx.view_changing()
            && !self.proposal_rejected
            && self.my_index == ctx.my_index
            && self.proposal_round().is_some()
            && !self.stopping.is_cancelled()
            && !self.system.is_draining()
            && !self.system.is_persistence_poisoned()
            && at_signing_tip(&self.system, ctx.block_index)
    }

    pub(super) fn prewarm_candidate_template(&mut self) {
        let Some(service) = self.service.as_ref() else {
            return;
        };
        let Some(due) = service.primary_deadline_ms() else {
            return;
        };
        let ctx = service.context();
        // Never sign, relay or retry a real request from the preparation wake.
        let remaining = Duration::from_millis(due.saturating_sub(Self::current_time_ms()));
        if remaining < PROPOSAL_BUILD_TIME_BUDGET
            || !self.active_primary()
            || ctx.proposed_block_hash.is_some()
            || !ctx.commits.is_empty()
            || Self::is_tee_privacy_active()
        {
            return;
        }
        let rejected = ctx.rejected_hashes_above_f().into_iter().collect();
        self.candidate_template = self.take_or_build_template(
            ctx.max_transactions_per_block,
            rejected,
            TemplateUse::Prewarm,
        );
    }

    pub(super) fn propose_transactions(&mut self, max_count: usize) {
        let retry = self.pending_proposal_request.take().is_some();
        let Some(service) = self.service.as_ref() else {
            return;
        };
        let ctx = service.context();
        if !ctx.proposal_requested() || !self.active_primary() {
            return;
        }
        let rejected = ctx.rejected_hashes_above_f().into_iter().collect();
        let Some(template) =
            self.take_or_build_template(max_count, rejected, TemplateUse::Dispatch)
        else {
            // A missing parent is never an empty proposal. Retry once after
            // transient pressure, then only on regular consensus timer ticks.
            self.pending_proposal_request = Some(PendingProposalRequest {
                max_count,
                retry_at: (!retry).then(|| tokio::time::Instant::now() + Duration::from_millis(25)),
            });
            return;
        };
        if !self.active_primary() {
            return;
        }
        self.proposal_transactions = template.transactions;

        if let Some(service) = self.service.as_mut()
            && let Err(err) = service.on_transactions_received(template.hashes)
        {
            warn!(target: "neo", %err, "failed to submit proposal transactions");
        }
    }

    // A recovered Commit identifies a proposal but does not restore its
    // transaction bodies. Even successful enqueue can precede the first peer.
    // Remember attempts per hash so partial delivery never restarts other work.
    fn request_missing_transactions(&mut self, missing: &HashSet<UInt256>, now_ms: u64) {
        let Some(service) = &self.service else {
            return;
        };
        let ctx = service.context();
        let active = if service.is_running() {
            !ctx.transactions_available && !ctx.not_accepting_payloads_due_to_view_changing()
        } else {
            // A stopped service may still have an authorized block to assemble.
            self.pending_block.as_ref().is_some_and(|block| {
                block.block_index == ctx.block_index
                    && block.transaction_hashes == ctx.proposed_tx_hashes
            })
        };
        if !active
            || self.proposal_rejected
            || !ctx.prepare_request_received
            || ctx.proposed_tx_hashes.len() > ctx.max_transactions_per_block
            || self.my_index.is_none()
            || self.my_index != ctx.my_index
            || self.current_block_index != Some(ctx.block_index)
            || self.current_prev_hash != Some(ctx.prev_hash)
            || self.current_view != ctx.view_number
        {
            return;
        }

        let now = tokio::time::Instant::now();
        let mut due: Vec<_> = missing
            .iter()
            .copied()
            .filter(|hash| {
                self.proposal_fetches.get(hash).is_none_or(|fetch| {
                    fetch.attempts < MAX_FETCH_ATTEMPTS && now >= fetch.retry_at
                })
            })
            .collect();
        if due.is_empty() {
            return;
        }
        {
            // A body may have arrived during proposal checks. Respect local
            // holds, but keep exact witness cooldowns scoped to that encoding.
            let pool = self.system.mempool();
            let pool = pool.lock();
            due.retain(|hash| {
                !pool.contains_key(hash)
                    && !pool.has_live_quarantine(hash, now_ms)
                    && !self
                        .system
                        .tx_firewall()
                        .is_tx_hash_blacklisted(hash, now_ms)
            });
        }

        let tasks = self.system.task_manager_handle();
        for hashes in due.chunks(MAX_HASHES_COUNT) {
            if self.stopping.is_cancelled()
                || self.system.is_draining()
                || self.system.is_persistence_poisoned()
                || tasks.sender().is_closed()
                || !at_signing_tip(&self.system, ctx.block_index)
            {
                break;
            }
            let inv = InvPayload::create(InventoryType::Transaction, hashes);
            let queued = tasks.broadcast_restart_tasks(inv);
            if let Err(err) = &queued {
                debug!(target: "neo", %err, "failed to request missing transactions");
            }
            let sent_at = tokio::time::Instant::now();
            for hash in hashes {
                let fetch = self.proposal_fetches.entry(*hash).or_insert(ProposalFetch {
                    attempts: 0,
                    retry_at: sent_at,
                });
                let delay = if queued.is_ok() {
                    INVENTORY_RETRY_DELAY
                } else {
                    // No request was queued. Retry after 1, 2 or 4 seconds.
                    Duration::from_secs(1 << fetch.attempts)
                };
                fetch.attempts += 1;
                fetch.retry_at = sent_at + delay;
            }
        }
    }

    pub(super) fn try_prepare_response(&mut self, now: u64) {
        let Some(round) = self.proposal_round() else {
            return;
        };
        let Some(service) = self.service.as_mut() else {
            return;
        };

        if !service.context().is_primary() && self.my_index.is_none() {
            return;
        }

        if !service.context().prepare_request_received || service.context().transactions_available {
            return;
        }
        if self.proposal_rejected {
            return;
        }

        let Some(store_cache) = proposal_snapshot(&self.system, round) else {
            return;
        };
        let proposed_hashes = service.context().proposed_tx_hashes.clone();
        if proposed_hashes.is_empty() {
            let _ = service.on_transactions_received(Vec::new());
            self.sync_view_from_service();
            return;
        }

        let settings = self.system.settings();
        let policy = build_proposal_policy(
            &self.system,
            &self.settings,
            &self.validators,
            self.carries_verification_script,
        );
        let Some(max_traceable_blocks) =
            proposal_read(self.system.max_traceable_blocks_at(&store_cache))
        else {
            return;
        };
        let snapshot = store_cache.data_cache();
        let pool = self.system.mempool();
        let pool_guard = pool.lock();
        let resolved: Vec<(UInt256, Option<(std::sync::Arc<Transaction>, bool)>)> = proposed_hashes
            .iter()
            .map(|hash| (*hash, pool_guard.try_get_with_verified(hash)))
            .collect();
        drop(pool_guard);

        let mut verification_context = TransactionVerificationContext::new();
        let proposed_hash_set: HashSet<UInt256> = proposed_hashes.iter().copied().collect();
        let mut accepted_conflicts: HashSet<UInt256> = HashSet::new();
        let mut transactions = HashMap::new();
        let mut missing = HashSet::new();
        let mut verification_deferred = false;

        let ledger = LedgerContract::new();
        for (hash, entry) in resolved {
            let Some(already_on_chain) =
                proposal_read(ledger.contains_transaction(snapshot, &hash))
            else {
                return;
            };

            let Some((tx_arc, already_verified)) = entry else {
                if already_on_chain {
                    apply_proposal_verdict(
                        service,
                        &hash,
                        ProposalTransactionVerdict::Reject {
                            reason: ChangeViewReason::BlockRejectedByPolicy,
                            cause: RejectionCause::AlreadyOnChain,
                        },
                        now,
                    );
                    self.proposal_rejected = true;
                    return;
                }
                missing.insert(hash);
                continue;
            };
            let tx = tx_arc.as_ref();

            let Some(conflicts_with_ledger) = proposal_read(ledger.contains_conflict_hash(
                snapshot,
                &hash,
                &signer_accounts(tx),
                max_traceable_blocks,
            )) else {
                return;
            };
            let mut check = ProposalTransactionCheck {
                already_on_chain,
                conflicts_with_ledger,
                conflicts_with_proposal: conflicts_with_context_indexed(
                    tx,
                    &proposed_hash_set,
                    &accepted_conflicts,
                ),
                system_fee: tx.system_fee(),
                verification: VerificationOutcome::Succeeded,
            };

            // Ledger/proposal/fee checks run before deterministic verification,
            // matching the reference ordering.
            if apply_proposal_verdict(service, &hash, policy.evaluate_transaction(&check), now) {
                self.proposal_rejected = true;
                return;
            }

            if !already_verified {
                let result = verify_candidate(
                    tx,
                    settings,
                    snapshot,
                    &verification_context,
                    Instant::now() + DEFAULT_MEMPOOL_WITNESS_TIMEOUT,
                );
                if result == VerifyResult::UnableToVerify {
                    // This body is already here. Retry on the next consensus
                    // tick without inventing a missing hash or rejecting it.
                    verification_deferred = true;
                    continue;
                }
                if result == VerifyResult::LocalFailure {
                    // A local deadline says nothing about the proposed block.
                    // Await fresh data and let dBFT's normal timers decide.
                    self.system.tx_firewall().record_witness_timeout(
                        tx,
                        WitnessPhase::Reverification,
                        ConsensusActor::current_time_ms(),
                    );
                    evict_reviewed(
                        &mut pool.lock(),
                        tx,
                        TransactionRemovalReason::CapacityExceeded,
                    );
                    missing.insert(hash);
                    continue;
                }
                if result != VerifyResult::Succeed {
                    warn!(
                        target: "neo::consensus",
                        block_index = service.context().block_index,
                        tx_hash = %hash,
                        validation_result = ?result,
                        path = "prepare_response",
                        "deterministic transaction validation rejected proposal"
                    );
                }
                check.verification = if result == VerifyResult::Succeed {
                    VerificationOutcome::Succeeded
                } else if result == VerifyResult::PolicyFail {
                    VerificationOutcome::RejectedByPolicy
                } else {
                    VerificationOutcome::Invalid
                };
                if apply_proposal_verdict(service, &hash, policy.evaluate_transaction(&check), now)
                {
                    self.proposal_rejected = true;
                    return;
                }
            } else if !verification_context.check_transaction(tx, &[], snapshot) {
                warn!(
                    target: "neo::consensus",
                    block_index = service.context().block_index,
                    tx_hash = %hash,
                    path = "prepare_response",
                    "per-block verification context rejected already-verified proposal transaction"
                );
                check.verification = VerificationOutcome::Invalid;
                if apply_proposal_verdict(service, &hash, policy.evaluate_transaction(&check), now)
                {
                    self.proposal_rejected = true;
                    return;
                }
            }

            extend_conflict_hashes(tx, &mut accepted_conflicts);
            transactions.insert(hash, tx.clone());
            verification_context.add_transaction(tx);
        }

        if !missing.is_empty() {
            self.request_missing_transactions(&missing, now);
            self.missing_transactions = Some(missing);
            return;
        }
        if verification_deferred {
            self.missing_transactions = None;
            return;
        }

        let total_system_fee = transactions
            .values()
            .fold(0i64, |acc, tx| acc.saturating_add(tx.system_fee()));
        let total_tx_size = transactions
            .values()
            .map(neo_primitives::codec::Serializable::size)
            .sum::<usize>();
        if let BlockLimitVerdict::Reject { reason } =
            policy.evaluate_block(transactions.len(), total_tx_size, total_system_fee)
        {
            let _ = service.request_change_view(reason, now);
            self.proposal_rejected = true;
            return;
        }

        self.proposal_transactions = transactions;
        self.missing_transactions = None;
        let _ = service.on_transactions_received(proposed_hashes);
    }

    pub(super) fn try_finalize_pending_block(&mut self, now: u64) {
        let Some(block_data) = self.pending_block.clone() else {
            return;
        };

        let current_index = self.current_block_index.unwrap_or_default();
        if block_data.block_index != current_index {
            self.pending_block = None;
            return;
        }

        let mut missing = HashSet::new();
        let mut transactions = Vec::with_capacity(block_data.transaction_hashes.len());

        for hash in &block_data.transaction_hashes {
            if let Some(tx) = self.proposal_transactions.get(hash) {
                transactions.push(tx.clone());
                continue;
            }
            if let Some(tx) = self.system.context().try_get_transaction_from_mempool(hash) {
                transactions.push(tx);
                continue;
            }
            missing.insert(*hash);
        }

        if !missing.is_empty() {
            self.request_missing_transactions(&missing, now);
            return;
        }

        let Some(prev_hash) = self.current_prev_hash else {
            warn!(target: "neo", "missing prev_hash for consensus block");
            return;
        };

        // `compute_root` yields `None` only for an empty hash set. Handle that
        // case explicitly instead of silently defaulting the root: an empty
        // proposal keeps the zero merkle root, matching the consensus-side
        // block builder and `Block::try_rebuild_merkle_root`. The debug
        // assertion pins the invariant so a future non-empty `None` path fails
        // loudly instead of persisting a header with a fabricated root.
        let merkle_root = match MerkleTree::compute_root(&block_data.transaction_hashes) {
            Some(root) => root,
            None => {
                debug_assert!(block_data.transaction_hashes.is_empty());
                debug!(
                    target: "neo",
                    block_index = block_data.block_index,
                    "finalizing an empty-proposal block with the zero merkle root"
                );
                UInt256::zero()
            }
        };
        let next_consensus = block_data.next_consensus;

        let mut header = Header::new();
        header.set_version(block_data.version);
        header.set_prev_hash(prev_hash);
        header.set_merkle_root(merkle_root);
        header.set_timestamp(block_data.timestamp);
        header.set_nonce(block_data.nonce);
        header.set_index(block_data.block_index);
        header.set_primary_index(block_data.primary_index);
        header.set_next_consensus(next_consensus);

        let contract = Contract::create_multi_sig_contract(
            block_data.required_signatures,
            &block_data.validator_pubkeys,
        );
        let mut witness_builder =
            match neo_wallets::MultiSigWitnessBuilder::from_contract(&contract) {
                Ok(builder) => builder,
                Err(err) => {
                    warn!(target: "neo", %err, "failed to initialize block witness");
                    return;
                }
            };
        for (validator_index, signature) in &block_data.signatures {
            let Some(pubkey) = block_data.validator_pubkeys.get(*validator_index as usize) else {
                warn!(target: "neo", validator_index, "commit references an unknown validator");
                return;
            };
            let encoded = match pubkey.encode_point(true) {
                Ok(encoded) => encoded,
                Err(err) => {
                    warn!(target: "neo", %err, validator_index, "invalid validator public key");
                    return;
                }
            };
            match witness_builder.add_signature(&encoded, signature.clone()) {
                Ok(true) => {}
                Ok(false) => {
                    warn!(target: "neo", validator_index, "commit key is absent from the block contract");
                    return;
                }
                Err(err) => {
                    warn!(target: "neo", %err, validator_index, "invalid commit signature");
                    return;
                }
            }
        }

        header.witness = match witness_builder.build_witness() {
            Ok(mut witness) => {
                if block_data.version == 1 && !self.carries_verification_script {
                    witness.set_verification_script(Vec::new());
                }
                witness
            }
            Err(err) => {
                warn!(target: "neo", %err, "failed to build block witness from commits");
                return;
            }
        };

        let mut block = Block {
            header,
            transactions,
        };
        block.rebuild_merkle_root();

        if let Err(err) = self.system.blockchain_handle().try_send(
            neo_execution::ledger::BlockchainCommand::InventoryBlock {
                block: Arc::new(block),
                relay: true,
                sender_id: None,
                reply: None,
            },
        ) {
            warn!(target: "neo", %err, "failed to submit consensus block");
            return;
        }

        self.pending_block = None;
    }

    pub(super) fn on_relay_result(&mut self, result: neo_p2p::p2p::ports::RelayOutcome) {
        if result.inventory_type == InventoryType::Transaction {
            if !matches!(
                result.result,
                VerifyResult::Succeed | VerifyResult::AlreadyInPool
            ) {
                // Local capacity or transient mempool conditions are not grounds to
                // reject a valid primary proposal (matching C# DBFTPlugin).
                let local_or_transient = matches!(
                    result.result,
                    VerifyResult::OutOfMemory
                        | VerifyResult::UnableToVerify
                        | VerifyResult::Unknown
                        | VerifyResult::LocalFailure
                );
                if !local_or_transient
                    && self
                        .missing_transactions
                        .as_ref()
                        .is_some_and(|missing| missing.contains(&result.hash))
                    && !self.proposal_rejected
                    && let Some(service) = self.service.as_mut()
                {
                    let reason = if result.result == VerifyResult::PolicyFail {
                        ChangeViewReason::TxRejectedByPolicy
                    } else {
                        ChangeViewReason::TxInvalid
                    };
                    let now = Self::current_time_ms();
                    service.record_rejected_transaction(result.hash);
                    let _ = service.request_change_view(reason, now);
                    self.proposal_rejected = true;
                }
                return;
            }
            let waiting_on_tx = self
                .missing_transactions
                .as_ref()
                .is_some_and(|missing| missing.contains(&result.hash))
                || self
                    .pending_block
                    .as_ref()
                    .is_some_and(|block| block.transaction_hashes.contains(&result.hash));
            if waiting_on_tx {
                let now = Self::current_time_ms();
                self.try_prepare_response(now);
                self.try_finalize_pending_block(now);
            }
            return;
        }

        if result.inventory_type != InventoryType::Extensible
            || result.result != VerifyResult::Succeed
        {
            return;
        }

        let context = self.system.context();
        let payload = context
            .try_get_relay_extensible(&result.hash)
            .or_else(|| context.try_get_extensible(&result.hash));
        if let Some(payload) = payload {
            self.on_extensible_payload(payload);
        }
    }

    pub(super) fn on_extensible_payload(&mut self, payload: ExtensiblePayload) {
        if payload.category != "dBFT" || payload.data.is_empty() {
            return;
        }

        let Some(signature) = extract_signature(&payload.witness) else {
            return;
        };

        let network = self.system.settings().network;
        let consensus_payload =
            match ConsensusPayload::from_message_bytes(network, &payload.data, signature) {
                Ok(value) => value,
                Err(err) => {
                    debug!(target: "neo", %err, "failed to parse consensus payload");
                    return;
                }
            };

        let expected_sender = self
            .validator_infos
            .get(consensus_payload.validator_index as usize)
            .map(|validator| validator.script_hash);
        if payload.valid_block_start != 0
            || payload.valid_block_end != consensus_payload.block_index
            || expected_sender != Some(payload.sender)
        {
            debug!(
                target: "neo",
                valid_block_start = payload.valid_block_start,
                valid_block_end = payload.valid_block_end,
                payload_block_index = consensus_payload.block_index,
                sender = %payload.sender,
                validator_index = consensus_payload.validator_index,
                "rejecting dBFT extensible payload with mismatched validity window or sender"
            );
            return;
        }

        let Some(service) = self.service.as_mut() else {
            return;
        };

        if let Err(err) = service.process_message(consensus_payload) {
            debug!(target: "neo", %err, "consensus message rejected");
            return;
        }

        self.sync_view_from_service();
        self.try_prepare_response(Self::current_time_ms());
    }
}
