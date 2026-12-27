//! Live local pool views. Analyze snapshots outside the admission lock.
//! Check a single bounded transaction again under lock when applying an edit.
//! Never put scripts or account identifiers in model input.

use super::AdminAction;
use neo_execution::application_engine::Nep17Parser;
use neo_execution::ledger::validation::transaction_workers::{
    trial_worker_status, witness_worker_status,
};
use neo_primitives::{UInt160, UInt256, codec::Serializable, time_provider::unix_millis};
use neo_protocol::payloads::Transaction;
use neo_system::{
    NeoSystem,
    mempool::{
        MemoryPool, QuarantineMetadata, script_sha256,
        tx_firewall::{OperatorHold, WitnessBan},
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, str::FromStr, sync::Arc};
use tokio::sync::Semaphore;

// One GAS per trial at most. A smaller live RPC cap takes precedence.
const MAX_TRIAL_GAS: i64 = 100_000_000;

pub(super) enum TrialError {
    Missing,
    Restricted,
    Unavailable,
}

pub(super) enum PendingReviewError {
    Access(TrialError),
    Invalid(String),
}

/// Operator access to one live system. The optional callback receives only
/// redacted signals and closed governance topics, and returns advisory JSON.
#[derive(Clone)]
pub struct AdminMempool {
    pub(super) system: Arc<NeoSystem>,
    pub(super) advisor: Option<AdminAction>,
    pub(super) view_slots: Arc<Semaphore>,
    pub(super) model_slot: Arc<Semaphore>,
    pub(super) simulation_slot: Arc<Semaphore>,
    pub(super) simulation_limit: i64,
    pub(super) transaction_status_enabled: bool,
}

impl std::fmt::Debug for AdminMempool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminMempool")
            .field("model_configured", &self.advisor.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct List {
    q: String,
    watch: Option<String>,
    watch_ban: Option<u64>,
    stage: Option<String>,
    status: Filter,
    offset: usize,
    limit: Option<usize>,
}

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Filter {
    #[default]
    All,
    Verified,
    Unverified,
    Attention,
    Held,
    Quarantined,
    WitnessBans,
}

impl List {
    // The Agent may see the count, but cannot page or follow these records.
    pub(super) fn witness_query(&self) -> bool {
        matches!(self.status, Filter::WitnessBans)
            || self.watch_ban.is_some()
            || self.stage.is_some()
    }
}

pub(super) fn witness_row(ban: &WitnessBan) -> Value {
    json!({
        "id":ban.id.to_string(), "tx_hash":ban.tx_hash.to_string(),
        "witness_digest":ban.witness_digest, "stage":ban.stage,
        "created_at_ms":ban.created_at_ms, "expires_at_ms":ban.expires_at_ms, "hits":ban.hits,
    })
}

struct Item {
    tx: Arc<Transaction>,
    verified: bool,
    sender_count: usize,
    hold: Option<OperatorHold>,
    quarantine: Option<QuarantineMetadata>,
}

// Only the numerical features are sent to the provider.
pub(super) struct ReviewSample {
    pub(super) features: Value,
    pub(super) revision: String,
}

pub(super) fn hash_from(raw: &str) -> Option<UInt256> {
    let digits = raw.strip_prefix("0x").unwrap_or(raw);
    if digits.len() != 64 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    UInt256::from_str(digits).ok()
}

impl AdminMempool {
    /// Create a bounded, read-mostly operator interface to this node's pool.
    #[must_use]
    pub fn new(system: Arc<NeoSystem>, advisor: Option<AdminAction>) -> Self {
        Self {
            system,
            advisor,
            view_slots: Arc::new(Semaphore::new(2)),
            model_slot: Arc::new(Semaphore::new(1)),
            simulation_slot: Arc::new(Semaphore::new(1)),
            simulation_limit: MAX_TRIAL_GAS,
            transaction_status_enabled: true,
        }
    }

    /// Node associated with this pool. Clones share the read and simulation
    /// limits, so transports can use the same budget and the same ledger.
    #[must_use]
    pub fn system(&self) -> &Arc<NeoSystem> {
        &self.system
    }

    /// Attach a model only to the interactive Web handle. Cloning the
    /// original read-only handle does not grant a model capability.
    #[must_use]
    pub fn with_advisor(mut self, advisor: Option<AdminAction>) -> Self {
        self.advisor = advisor;
        self
    }

    /// Mirror the local Agent's transaction status policy when RPC is active.
    #[must_use]
    pub fn with_rpc_policy(mut self, rpc: &crate::RpcServerConfig) -> Self {
        self.transaction_status_enabled = !rpc.disabled_methods.iter().any(|method| {
            method.eq_ignore_ascii_case(crate::exchange_api::TRANSACTION_STATUS_METHOD)
        });
        self.with_rpc_limit(Some(rpc.max_gas_invoke))
    }

    /// Honor any stricter RPC execution budget already active on this node.
    #[must_use]
    pub fn with_rpc_limit(mut self, limit: Option<i64>) -> Self {
        if let Some(limit) = limit {
            self.simulation_limit = limit.clamp(0, MAX_TRIAL_GAS);
        }
        self
    }

    /// Snapshot order is the pool's fee priority within each queue. Held
    /// transactions are outside the pool and shown first, nearest expiry first.
    pub(super) fn list(&self, query: List) -> Result<Value, &'static str> {
        let limit = query.limit.unwrap_or(25);
        let q = query.q.trim();
        if !(1..=100).contains(&limit)
            || q.len() > 66
            || !q.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err("limit must be 1 to 100 and search must be a hash or address");
        }
        if query.witness_query()
            && (!matches!(query.status, Filter::WitnessBans)
                || query.watch.is_some()
                || !matches!(
                    query.stage.as_deref(),
                    None | Some("admission" | "reverification" | "proposal")
                ))
        {
            return Err("invalid witness isolation query");
        }
        let watch = query
            .watch
            .as_deref()
            .map(|raw| hash_from(raw).ok_or("invalid transaction hash"))
            .transpose()?;
        let mut watched_revision = None;
        let needle = q.to_ascii_lowercase();
        let height = self.system.current_block_index();
        let now = unix_millis();
        // The two independent pools are process-wide. Sampling starts no
        // workers and associates no task with a transaction in this page.
        let witness_workers = witness_worker_status();
        let trial_workers = trial_worker_status();
        // Node-local block execution includes speculative work and replay.
        // Never join its oldest transaction to the rows or their disposition.
        let block_vm_activity = self.system.execution_stats().block_vm_activity();
        let (verified, unverified, quarantines, mut holds, floor, sender_limit) = {
            let handle = self.system.mempool();
            let pool = handle.lock();
            let (verified, unverified) = pool.verified_and_unverified_transactions();
            (
                verified,
                unverified,
                pool.live_quarantines(now),
                self.system.tx_firewall().operator_holds(now),
                pool.ai_fee_floor_bps(),
                pool.effective_sender_limit(),
            )
        };
        let mut quarantines: HashMap<_, _> = quarantines
            .into_iter()
            .map(|q| (q.transaction_hash, q))
            .collect();
        let mut senders = HashMap::new();
        for tx in verified.iter().chain(&unverified) {
            if let Some(sender) = MemoryPool::effective_sender(tx) {
                *senders.entry(sender).or_insert(0usize) += 1;
            }
        }
        let verified_count = verified.len();
        let unverified_count = unverified.len();
        let held_count = holds.len();
        let quarantine_count = quarantines.len();
        holds.sort_by_key(|hold| (hold.expires_at_block(), hold.expires_at_ms(), hold.id));
        let sequence = holds
            .into_iter()
            .map(|hold| (Arc::clone(&hold.transaction), hold.was_verified, Some(hold)))
            .chain(verified.into_iter().map(|tx| (tx, true, None)))
            .chain(unverified.into_iter().map(|tx| (tx, false, None)));
        let mut filtered = 0;
        let mut attention = 0;
        let mut rows = Vec::with_capacity(limit);
        let version = self.system.settings().address_version;
        for (tx, verified, hold) in sequence {
            let hash = tx.hash();
            let sender = MemoryPool::effective_sender(&tx);
            let sender_count = sender
                .as_ref()
                .and_then(|s| senders.get(s))
                .copied()
                .unwrap_or(0);
            let item = Item {
                tx,
                verified,
                sender_count,
                hold,
                quarantine: quarantines.remove(&hash),
            };
            let review = item.needs_review(height);
            attention += usize::from(review);
            // One watched item follows the same pool snapshot across filters
            // and page boundaries. Never serialize every transaction for a poll.
            if watch == Some(hash) {
                watched_revision = item.review_revision(height);
            }
            let matches = match query.status {
                Filter::All => true,
                Filter::Attention => review,
                Filter::Verified => item.verified && item.hold.is_none(),
                Filter::Unverified => !item.verified && item.hold.is_none(),
                Filter::Held => item.hold.is_some(),
                Filter::Quarantined => item.quarantine.is_some(),
                Filter::WitnessBans => false,
            };
            if !matches
                || (!needle.is_empty()
                    && !hash.to_string().to_ascii_lowercase().contains(&needle)
                    && !sender.is_some_and(|s| {
                        s.to_string().to_ascii_lowercase().contains(&needle)
                            || s.to_address_with_version(version) == q
                    }))
            {
                continue;
            }
            if filtered >= query.offset && rows.len() < limit {
                rows.push(item.row(height, version));
            }
            filtered += 1;
        }
        // One transaction ID may have several signed versions. Follow the
        // exact isolation ID even when other entries move it off the page.
        let firewall = self.system.tx_firewall();
        let mut watched_ban = None;
        let witness_count = if matches!(query.status, Filter::WitnessBans) {
            let bans = firewall.witness_bans(now);
            for ban in &bans {
                if query.watch_ban == Some(ban.id) {
                    watched_ban = Some(witness_row(ban));
                }
                if query
                    .stage
                    .as_deref()
                    .is_some_and(|stage| stage != ban.stage)
                    || (!needle.is_empty()
                        && !ban
                            .witness_digest
                            .contains(needle.strip_prefix("0x").unwrap_or(&needle))
                        && !ban.tx_hash.to_string().contains(&needle))
                {
                    continue;
                }
                if filtered >= query.offset && rows.len() < limit {
                    rows.push(witness_row(ban));
                }
                filtered += 1;
            }
            bans.len()
        } else {
            firewall.witness_ban_count(now)
        };
        // A proposal quarantine can outlive an operator hold. Report only
        // the tags that still have an inspectable transaction in this view.
        let counts = json!({
            "verified":verified_count, "unverified":unverified_count,
            "quarantined":quarantine_count - quarantines.len(),
            "witness_bans":witness_count,
            "held":held_count, "total":verified_count + unverified_count,
        });
        let mut result = json!({"sampled_at_ms":now,"height":height,"counts":counts,"filtered":filtered,
            "watched_revision":watched_revision,
            "offset":query.offset,"limit":limit,"attention":attention,"items":rows,
            "capacity":self.system.settings().memory_pool_max_transactions,
            "witness_timeouts_total":self.system.context().witness_timeouts_total(),
            "witness_workers":witness_workers,
            "trial_workers":trial_workers,
            "fee_floor_bps":floor,"sender_limit":sender_limit,"model_configured":self.advisor.is_some()});
        if matches!(query.status, Filter::WitnessBans) {
            result["watched_ban"] = json!(watched_ban);
        }
        if let Some(activity) = block_vm_activity {
            result["block_vm_activity"] = json!(activity);
        }
        Ok(result)
    }

    fn find(&self, hash: &UInt256) -> Option<Item> {
        let handle = self.system.mempool();
        let pool = handle.lock();
        self.find_locked(&pool, hash)
    }

    fn find_locked(&self, pool: &MemoryPool, hash: &UInt256) -> Option<Item> {
        let now = unix_millis();
        let (tx, verified, hold) = if let Some((tx, verified)) = pool.try_get_with_verified(hash) {
            (tx, verified, None)
        } else {
            let hold = self.system.tx_firewall().operator_hold(hash, now)?;
            (Arc::clone(&hold.transaction), hold.was_verified, Some(hold))
        };
        let sender_count =
            MemoryPool::effective_sender(&tx).map_or(0, |s| pool.sender_transaction_count(&s));
        let quarantine = pool.live_quarantine(hash, now).cloned();
        Some(Item {
            tx,
            verified,
            sender_count,
            hold,
            quarantine,
        })
    }

    /// Do not release the pool between this comparison and the edit. Another
    /// transaction with the same ID can carry different witnesses.
    pub(super) fn check_revision(
        &self,
        pool: &MemoryPool,
        hash: &UInt256,
        expected: Option<&str>,
    ) -> Result<(), &'static str> {
        if let Some(expected) = expected
            && self
                .find_locked(pool, hash)
                .and_then(|item| item.review_revision(self.system.current_block_index()))
                .as_deref()
                != Some(expected)
        {
            return Err("refresh the transaction to review its new status");
        }
        Ok(())
    }

    pub(super) fn review_sample(&self, hash: &UInt256) -> Option<ReviewSample> {
        let item = self.find(hash)?;
        let height = self.system.current_block_index();
        Some(ReviewSample {
            features: item.evidence(height),
            revision: item.review_revision(height)?,
        })
    }

    // Only an existing local entry can be simulated from a mempool request.
    // Keep the snapshot work and network-free model input outside the lock.
    fn trial_entry(&self, hash: &UInt256, expected: Option<&str>) -> Result<Item, TrialError> {
        let item = self.find(hash).ok_or(TrialError::Missing)?;
        if let Some(revision) = expected
            && item
                .review_revision(self.system.current_block_index())
                .as_deref()
                != Some(revision)
        {
            return Err(TrialError::Restricted);
        }
        if self.system.context().is_fast_sync_mode() {
            return Err(TrialError::Unavailable);
        }
        if self.simulation_limit == 0
            || item.hold.is_some()
            || item.quarantine.is_some()
            || self
                .system
                .tx_firewall()
                .check_transaction(&item.tx, unix_millis())
                .is_some()
        {
            return Err(TrialError::Restricted);
        }
        Ok(item)
    }

    /// Re-read both witness and disposition. A pool ID alone identifies only
    /// the unsigned body. A partial draft belongs in the separate manual flow.
    pub(super) fn pending_council(
        &self,
        hash: &UInt256,
        revision: &str,
    ) -> Result<Arc<Transaction>, TrialError> {
        let item = self.trial_entry(hash, Some(revision))?;
        if !item.verified || item.tx.valid_until_block() <= self.system.current_block_index() {
            return Err(TrialError::Restricted);
        }
        Ok(item.tx)
    }

    /// Both Web and Agent resolve a local reference through this path.
    /// A hash commits to the unsigned body only, so check the complete
    /// witness and disposition again after releasing the VM snapshot.
    pub(super) fn inspect_pending_council(
        &self,
        hash: &UInt256,
        revision: &str,
    ) -> Result<Value, PendingReviewError> {
        use PendingReviewError::{Access, Invalid};
        let entry = self.pending_council(hash, revision).map_err(Access)?;
        let invalid = || Invalid("invalid pending Council transaction".to_owned());
        let mut wire = Vec::new();
        entry
            .serialize_wire_into(&mut wire)
            .map_err(|_| invalid())?;
        let context = json!({
            "kind":"council","source":"manual",
            "payload":neo_cryptography::Base64::encode(wire)
        });
        let mut tx =
            crate::RpcServerWallet::inspect_council(&self.system, &context, self.simulation_limit)
                .map_err(Invalid)?;
        if tx["hash"] != hash.to_string() || tx["signature_count"] != tx["threshold"] {
            return Err(invalid());
        }
        self.pending_council(hash, revision)
            .map_err(|_| Access(TrialError::Restricted))?;
        tx["source"] = json!("mempool");
        tx["review_revision"] = json!(revision);
        Ok(tx)
    }

    // Drop the pinned snapshot without committing, including on VM faults.
    pub(super) fn simulate(
        &self,
        hash: &UInt256,
        expected: Option<&str>,
    ) -> Result<Value, TrialError> {
        let item = self.trial_entry(hash, expected)?;
        let view = self
            .system
            .try_read_snapshot()
            .map_err(|_| TrialError::Unavailable)?;
        let ledger = neo_execution::LedgerContract::new();
        let height = ledger
            .current_index(&view)
            .map_err(|_| TrialError::Unavailable)?;
        if item.tx.valid_until_block() <= height
            || ledger
                .contains_transaction(&view, hash)
                .map_err(|_| TrialError::Unavailable)?
        {
            return Err(TrialError::Restricted);
        }
        let (_, mut simulation) = crate::exchange_api::simulate_application(
            &item.tx,
            view,
            self.system.settings(),
            self.simulation_limit,
        )
        .map_err(|_| TrialError::Unavailable)?;
        if let Some(reason) = simulation["exception"].as_str() {
            // Exception text can originate in contract code.
            let short: String = reason
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect();
            simulation["exception"] = json!(short);
        }
        Ok(json!({
            "hash": hash.to_string(), "read_only": true, "verified":item.verified,
            "height":height, "simulation":simulation,
            "work_limit":self.simulation_limit.to_string(),
            "timeout_ms":crate::session::DEFAULT_RPC_VM_TIMEOUT.as_millis(),
        }))
    }

    pub(super) fn detail(&self, hash: &UInt256) -> Option<Value> {
        let item = self.find(hash)?;
        let height = self.system.current_block_index();
        let version = self.system.settings().address_version;
        let tx = &item.tx;
        let mut row = item.row(height, version);
        row["review_revision"] = json!(item.review_revision(height));
        row["height"] = json!(height);
        row["nonce"] = json!(tx.nonce());
        row["signers"] = json!(
            tx.signers()
                .iter()
                .map(|s| json!({"account":s.account.to_string(),
            "address":s.account.to_address_with_version(version),"scope":format!("{:?}",s.scopes)}))
                .collect::<Vec<_>>()
        );
        row["attributes"] = json!(
            tx.attributes()
                .iter()
                .map(|a| format!("{:?}", a.attribute_type()))
                .collect::<Vec<_>>()
        );
        row["script_sha256"] = json!(hex::encode(script_sha256(tx.script())));
        row["script_preview"] = json!(hex::encode(&tx.script()[..tx.script().len().min(96)]));
        row["signals"] = item.evidence(height);
        if let Ok(t) = Nep17Parser::parse_transfer_script(tx.script())
            && t.entry_end_offset == tx.script().len()
        {
            row["transfer"] = json!({"contract":UInt160::from(t.contract_hash).to_string(),
                "from":UInt160::from(t.from).to_address_with_version(version),
                "to":UInt160::from(t.to).to_address_with_version(version),
                "raw_amount":num_bigint::BigInt::from_signed_bytes_le(t.amount_bytes()).to_string()});
        }
        if let Some(hold) = item.hold {
            row["hold"] = json!({"id":hold.id.to_string(),"reason":hold.note,"created_at_ms":hold.entry.created_at_ms,
                "expires_at_ms":hold.expires_at_ms(),"expires_at_block":hold.expires_at_block(),"hits":hold.entry.hits});
        }
        if let Some(q) = item.quarantine {
            row["quarantine"] = json!({"rule":q.rule_version,"episode":q.episode,"reason":q.context,
                "created_at_ms":q.created_at_unix_ms,"expires_at_ms":q.expires_at_unix_ms});
        }
        Some(row)
    }
}

impl Item {
    // The Neo transaction ID excludes witnesses. Include the complete wire
    // bytes and local disposition, but keep the same revision as the chain
    // advances unless a flag changes (e.g. near expiry or expired).
    fn review_revision(&self, height: u32) -> Option<String> {
        let mut wire = Vec::with_capacity(self.tx.size());
        self.tx.serialize_wire_into(&mut wire).ok()?;
        let disposition = (
            self.flags(height).collect::<Vec<_>>(),
            self.hold.as_ref().map(|hold| hold.id),
            self.quarantine
                .as_ref()
                .map(|q| (q.created_at_unix_ms, q.episode)),
        );
        serde_json::to_writer(&mut wire, &disposition).ok()?;
        Some(hex::encode(Sha256::digest(wire)))
    }

    fn near_expiry(&self, height: u32) -> bool {
        matches!(self.tx.valid_until_block().checked_sub(height), Some(1..=2))
    }

    fn large_script(&self) -> bool {
        self.tx.script().len() >= 32 * 1024
    }

    fn sender_cluster(&self) -> bool {
        self.sender_count >= 8
    }

    fn flags(&self, height: u32) -> impl Iterator<Item = &'static str> {
        let expiry = self.tx.valid_until_block();
        [
            (self.hold.is_some(), "held"),
            (self.quarantine.is_some(), "quarantined"),
            (expiry <= height, "expired"),
            (self.near_expiry(height), "expiring"),
            (!self.verified, "unverified"),
            (self.large_script(), "large_script"),
            (self.sender_cluster(), "sender_cluster"),
            (
                self.tx.signers().len() != self.tx.witnesses().len(),
                "witness_count",
            ),
        ]
        .into_iter()
        .filter_map(|(active, code)| active.then_some(code))
    }

    fn needs_review(&self, height: u32) -> bool {
        self.flags(height).next().is_some()
    }

    fn row(&self, height: u32, version: u8) -> Value {
        let tx = &self.tx;
        let sender = MemoryPool::effective_sender(tx);
        let status = if self.hold.is_some() {
            "held"
        } else if self.quarantine.is_some() {
            "quarantined"
        } else if self.verified {
            "verified"
        } else {
            "unverified"
        };
        // Only inspect the bounded page or a single detail, never the full
        // pool on every refresh. A candidate still requires full verification.
        let council_candidate = status == "verified"
            && tx.valid_until_block() > height
            && crate::RpcServerWallet::looks_like_council(tx);
        json!({"hash":tx.hash().to_string(),"status":status,"verified":self.verified && self.hold.is_none(),
        "council_candidate":council_candidate,
        "sender":sender.map(|s|s.to_string()),"address":sender.map(|s|s.to_address_with_version(version)),
        "sender_count":self.sender_count,"size":tx.size(),"script_size":tx.script().len(),
        "fee_per_byte":tx.fee_per_byte().to_string(),"network_fee":tx.network_fee().to_string(),
        "system_fee":tx.system_fee().to_string(),"valid_until_block":tx.valid_until_block(),
        "flags":self.flags(height).collect::<Vec<_>>(),
        "expires_at_block":self.hold.as_ref().and_then(OperatorHold::expires_at_block),
        "expires_at_ms":match self.hold.as_ref() {
            Some(hold) => hold.expires_at_ms(),
            None => self.quarantine.as_ref().map(|q|q.expires_at_unix_ms),
        }})
    }

    // Explicit numerical allow-list. No free-form text, absolute height, exact
    // fees, transaction IDs, witnesses, operator notes, scripts or addresses.
    fn evidence(&self, height: u32) -> Value {
        // Use the same thresholds as the inspector. A 31 KiB + 1 byte
        // script rounds up to 32 KiB but does not trigger the size flag.
        json!({"held":self.hold.is_some(),"quarantined":self.quarantine.is_some(),
            "near_expiry":self.near_expiry(height),"large_script":self.large_script(),"sender_cluster":self.sender_cluster(),
            "verified":self.verified && self.hold.is_none(),
            "remaining_blocks":self.tx.valid_until_block().saturating_sub(height),
            "size_kib":self.tx.size().div_ceil(1024),"script_kib":self.tx.script().len().div_ceil(1024),
            "sender_pending":self.sender_count,"signers":self.tx.signers().len(),"witnesses":self.tx.witnesses().len(),
            "attributes":self.tx.attributes().len(),"fee_per_byte_bucket":self.tx.fee_per_byte().max(0)/1000})
    }
}
