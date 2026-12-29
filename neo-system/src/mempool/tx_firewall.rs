//! Pre-consensus multi-dimensional anomalous transaction firewall.
//!
//! Blocks abusive or toxic unconfirmed transactions across mempool admission,
//! P2P ingress, RPC submission/invocation, and local primary block proposals
//! using TTL-leased rules and operator holds on observed transactions. Rules
//! are keyed by:
//!
//! 1. Transaction hash (`TxHash(UInt256)`)
//! 2. Effective sender (`Sender(UInt160)` — Notary-aware via `MemoryPool::effective_sender`)
//! 3. Bytecode fingerprint (`ScriptHash([u8; 32])` = SHA-256 of `tx.script()`)
//! 4. Called target contract (`TargetContract(UInt160)` extracted statically from bytecode)
//!
//! Local witness timeouts are separately keyed by both transaction ID and
//! the canonical witness array. Never suppress an inventory hash for these.
//!
//! # Consensus boundary
//!
//! This firewall is strictly **pre-consensus**. Canonical block validation and
//! persistence (`verify_block_for_persistence`, `persist_block_arc`,
//! `persist_block_batch_arcs`, `.acc` import) MUST never consult it. Committed
//! transactions and height-based holds are pruned by post-commit notifications.

use crate::mempool::MemoryPool;
use neo_cryptography::Crypto;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::{Block, Transaction};
use neo_vm::OpCode;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

mod holds;
mod witness;
pub(crate) use holds::HoldDuration;
pub use holds::{MAX_OPERATOR_HOLDS, OperatorHold};
pub use witness::{
    MAX_WITNESS_BANS, WITNESS_BAN_TTL_MS, WitnessBan, WitnessBanTotals, WitnessExtensionError,
    WitnessPhase,
};

/// Maximum active entries retained per blacklist dimension.
pub const MAX_BLACKLIST_ENTRIES_PER_DIM: usize = 4_096;
/// Minimum constitutional TTL for a blacklist lease (5 seconds).
pub const MIN_BLACKLIST_TTL_MS: u64 = 5_000;
/// Maximum constitutional TTL for a blacklist lease (15 minutes).
pub const MAX_BLACKLIST_TTL_MS: u64 = 900_000;
/// Default TTL for auto-triggered deterministic strike bans (60 seconds).
pub const DEFAULT_AUTO_STRIKE_TTL_MS: u64 = 60_000;
/// Rolling window for deterministic script/sender anomaly strikes (60 seconds).
pub const STRIKE_WINDOW_MS: u64 = 60_000;
/// Maximum tracked strike buckets per dimension.
const MAX_STRIKE_BUCKETS: usize = 2_048;
/// Maximum reason/origin string length stored in an entry.
const MAX_META_LEN: usize = 256;

/// Target dimension for a pre-consensus blacklist lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum BlacklistDimension {
    /// Specific transaction hash.
    TxHash(UInt256),
    /// Effective transaction sender (`NotaryAssisted` resolves to payer `signers[1]`).
    Sender(UInt160),
    /// SHA-256 fingerprint of raw NeoVM transaction script bytes.
    ScriptHash([u8; 32]),
    /// Target contract hash statically referenced by `PUSHDATA1 0x14 <20B>`.
    TargetContract(UInt160),
}

impl BlacklistDimension {
    /// Returns a canonical human-readable specifier (`tx:<hex>`, `sender:<hash>`,
    /// `script:<64-hex>`, or `contract:<hash>`).
    #[must_use]
    pub fn display_spec(&self) -> String {
        match self {
            Self::TxHash(h) => format!("tx:{h}"),
            Self::Sender(s) => format!("sender:{s}"),
            Self::ScriptHash(s) => format!("script:{}", neo_cryptography::Hex::encode(*s)),
            Self::TargetContract(c) => format!("contract:{c}"),
        }
    }

    /// Parses a target specifier produced by operators, detectors, or MCP tools.
    ///
    /// Accepts:
    /// - `"tx:<uint256>"` or bare `<uint256>`
    /// - `"sender:<uint160>"`
    /// - `"script:<64-hex-sha256>"`
    /// - `"contract:<uint160>"`
    pub fn parse_spec(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("tx:") {
            let hash = UInt256::parse(rest.trim())
                .map_err(|e| format!("invalid tx hash '{trimmed}': {e}"))?;
            return Ok(Self::TxHash(hash));
        }
        if let Some(rest) = trimmed.strip_prefix("sender:") {
            let sender = UInt160::from_str(rest.trim())
                .map_err(|e| format!("invalid sender hash '{trimmed}': {e}"))?;
            return Ok(Self::Sender(sender));
        }
        if let Some(rest) = trimmed.strip_prefix("contract:") {
            let contract = UInt160::from_str(rest.trim())
                .map_err(|e| format!("invalid contract hash '{trimmed}': {e}"))?;
            return Ok(Self::TargetContract(contract));
        }
        if let Some(rest) = trimmed.strip_prefix("script:") {
            let hex = rest
                .trim()
                .strip_prefix("0x")
                .or_else(|| rest.trim().strip_prefix("0X"))
                .unwrap_or(rest.trim());
            let bytes = neo_cryptography::Hex::decode(hex)
                .map_err(|e| format!("invalid script sha256 hex '{trimmed}': {e}"))?;
            let arr: [u8; 32] = bytes.try_into().map_err(|_| {
                format!("script sha256 must be 32 bytes (64 hex chars): '{trimmed}'")
            })?;
            return Ok(Self::ScriptHash(arr));
        }
        if let Ok(hash) = UInt256::parse(trimmed) {
            return Ok(Self::TxHash(hash));
        }
        Err(format!(
            "unrecognized blacklist target '{trimmed}'; expected tx:<u256>, sender:<u160>, script:<sha256>, or contract:<u160>"
        ))
    }
}

/// Active entry stored inside [`TxAnomalyFirewall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlacklistEntry {
    /// Blacklist dimension and target value.
    pub dimension: BlacklistDimension,
    /// Canonical target specifier string.
    pub target_display: String,
    /// Short bounded reason explaining why this target was blacklisted.
    pub reason: String,
    /// Origin component (e.g. `ai_ooda`, `crash_recovery_poison_pill`, `auto_strike`).
    pub origin: String,
    /// Entry creation time (Unix milliseconds).
    pub created_at_ms: u64,
    /// Expiry in Unix milliseconds, or zero for a height-based operator hold.
    /// Use [`OperatorHold::expires_at_block`] when reviewing operator decisions.
    pub expires_at_ms: u64,
    /// Whether RPC read-only script invocations matching this script/contract are blocked.
    pub block_rpc_invoke: bool,
    /// Total hits rejected while this entry remained active.
    pub hits: u64,
    /// Number of pooled transactions actively evicted when this rule was installed.
    pub evicted_count: usize,
}

/// Result returned when a transaction or invocation matches an active rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlacklistMatch {
    /// Matched rule dimension.
    pub dimension: BlacklistDimension,
    /// Canonical target specifier string.
    pub target_display: String,
    /// A short local deferral only for the exact signed encoding.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub witness_only: bool,
    /// Reason recorded on the matched entry.
    pub reason: String,
    /// Origin recorded on the matched entry.
    pub origin: String,
    /// Expiry in Unix milliseconds, or zero for a height-based operator hold.
    pub expires_at_ms: u64,
}

impl From<&BlacklistEntry> for BlacklistMatch {
    fn from(entry: &BlacklistEntry) -> Self {
        Self {
            dimension: entry.dimension,
            witness_only: false,
            target_display: entry.target_display.clone(),
            reason: entry.reason.clone(),
            origin: entry.origin.clone(),
            expires_at_ms: entry.expires_at_ms,
        }
    }
}

#[derive(Debug, Default)]
struct FirewallState {
    // Kept separate so refreshing, expiring or removing an automated lease
    // can never remove an operator's hold, and vice versa.
    holds: FxHashMap<UInt256, OperatorHold>,
    witness_bans: witness::WitnessBans,
    tx_hashes: FxHashMap<UInt256, BlacklistEntry>,
    senders: FxHashMap<UInt160, BlacklistEntry>,
    script_hashes: FxHashMap<[u8; 32], BlacklistEntry>,
    target_contracts: FxHashMap<UInt160, BlacklistEntry>,
    script_strikes: FxHashMap<[u8; 32], VecDeque<u64>>,
    sender_strikes: FxHashMap<UInt160, VecDeque<u64>>,
    pending_offending_senders: VecDeque<UInt160>,
    pending_offending_scripts: VecDeque<[u8; 32]>,
}

const MAX_PENDING_OFFENDERS: usize = 64;

impl FirewallState {
    fn total_len(&self) -> usize {
        self.tx_hashes.len()
            + self.holds.len()
            + self.witness_bans.len()
            + self.senders.len()
            + self.script_hashes.len()
            + self.target_contracts.len()
    }

    fn evict_earliest_if_full<K: Copy + Eq + std::hash::Hash>(
        map: &mut FxHashMap<K, BlacklistEntry>,
        incoming: &K,
    ) {
        if map.contains_key(incoming) || map.len() < MAX_BLACKLIST_ENTRIES_PER_DIM {
            return;
        }
        if let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, entry)| (entry.expires_at_ms, entry.created_at_ms))
            .map(|(k, _)| *k)
        {
            map.remove(&oldest_key);
        }
    }

    fn prune_map<K: Copy + Eq + std::hash::Hash>(
        map: &mut FxHashMap<K, BlacklistEntry>,
        now_ms: u64,
    ) -> usize {
        let before = map.len();
        map.retain(|_, entry| entry.expires_at_ms > now_ms);
        before - map.len()
    }

    fn prune_expired(&mut self, now_ms: u64) -> usize {
        let before = self.holds.len();
        self.holds.retain(|_, hold| hold.is_active_at(now_ms));
        let mut removed = before - self.holds.len();
        removed += self.witness_bans.prune(now_ms);
        removed += Self::prune_map(&mut self.tx_hashes, now_ms);
        removed += Self::prune_map(&mut self.senders, now_ms);
        removed += Self::prune_map(&mut self.script_hashes, now_ms);
        removed += Self::prune_map(&mut self.target_contracts, now_ms);
        removed
    }

    fn insert_entry(&mut self, entry: BlacklistEntry) {
        match entry.dimension {
            BlacklistDimension::TxHash(h) => {
                Self::evict_earliest_if_full(&mut self.tx_hashes, &h);
                self.tx_hashes.insert(h, entry);
            }
            BlacklistDimension::Sender(s) => {
                Self::evict_earliest_if_full(&mut self.senders, &s);
                self.senders.insert(s, entry);
            }
            BlacklistDimension::ScriptHash(s) => {
                Self::evict_earliest_if_full(&mut self.script_hashes, &s);
                self.script_hashes.insert(s, entry);
            }
            BlacklistDimension::TargetContract(c) => {
                Self::evict_earliest_if_full(&mut self.target_contracts, &c);
                self.target_contracts.insert(c, entry);
            }
        }
    }

    fn record_strike<K: Copy + Eq + std::hash::Hash>(
        buckets: &mut FxHashMap<K, VecDeque<u64>>,
        key: K,
        now_ms: u64,
    ) -> usize {
        let cutoff = now_ms.saturating_sub(STRIKE_WINDOW_MS);
        if !buckets.contains_key(&key) && buckets.len() >= MAX_STRIKE_BUCKETS {
            buckets.retain(|_, stamps| {
                while stamps.front().is_some_and(|t| *t <= cutoff) {
                    stamps.pop_front();
                }
                !stamps.is_empty()
            });
            if buckets.len() >= MAX_STRIKE_BUCKETS
                && let Some(evict_key) = buckets.keys().next().copied()
            {
                buckets.remove(&evict_key);
            }
        }
        let stamps = buckets.entry(key).or_default();
        while stamps.front().is_some_and(|t| *t <= cutoff) {
            stamps.pop_front();
        }
        const MAX_STRIKES_PER_KEY: usize = 64;
        while stamps.len() >= MAX_STRIKES_PER_KEY {
            stamps.pop_front();
        }
        stamps.push_back(now_ms);
        stamps.len()
    }
}

/// Thread-safe, TTL-bounded pre-consensus anomaly firewall with lock-free empty fast path.
#[derive(Debug)]
pub struct TxAnomalyFirewall {
    active_entries: AtomicUsize,
    pending_witness: AtomicBool,
    revision: AtomicU64,
    review_id_origin: u64,
    hits_total: AtomicU64,
    witness_hits: AtomicU64,
    auto_strike_enabled: AtomicBool,
    state: RwLock<FirewallState>,
}

impl Default for TxAnomalyFirewall {
    fn default() -> Self {
        Self::new()
    }
}

impl TxAnomalyFirewall {
    /// Creates an empty firewall with deterministic auto-strike enabled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_entries: AtomicUsize::new(0),
            pending_witness: AtomicBool::new(false),
            revision: AtomicU64::new(0),
            review_id_origin: neo_primitives::random::random_u64(),
            hits_total: AtomicU64::new(0),
            witness_hits: AtomicU64::new(0),
            auto_strike_enabled: AtomicBool::new(true),
            state: RwLock::new(FirewallState::default()),
        }
    }

    // A browser or CLI can outlive this process. Keep the local revision
    // monotonic from zero while allocating opaque IDs in a fresh range per
    // firewall. They identify reviewed records, never authenticate a caller.
    fn next_review_id(&self) -> u64 {
        self.review_id_origin
            .wrapping_add(self.revision.fetch_add(1, Ordering::AcqRel))
    }

    /// Clamps a requested TTL to constitutional bounds (`5s..=15m`).
    #[must_use]
    pub const fn clamp_ttl_ms(ttl_ms: u64) -> u64 {
        if ttl_ms < MIN_BLACKLIST_TTL_MS {
            MIN_BLACKLIST_TTL_MS
        } else if ttl_ms > MAX_BLACKLIST_TTL_MS {
            MAX_BLACKLIST_TTL_MS
        } else {
            ttl_ms
        }
    }

    /// Enables or disables automatic blacklisting on repeated deterministic strikes.
    pub fn set_auto_strike_enabled(&self, enabled: bool) {
        self.auto_strike_enabled.store(enabled, Ordering::Release);
    }

    /// Returns whether automatic strike-based blacklisting is enabled.
    #[must_use]
    pub fn auto_strike_enabled(&self) -> bool {
        self.auto_strike_enabled.load(Ordering::Acquire)
    }

    /// Monotonic revision bumped whenever rules are inserted, removed, or pruned.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Approximate count of active entries without acquiring locks.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active_entries.load(Ordering::Acquire)
    }

    /// Total number of rejected transactions/invocations since node startup.
    #[must_use]
    pub fn hits_total(&self) -> u64 {
        self.hits_total.load(Ordering::Acquire)
    }

    /// Inserts or refreshes a TTL-leased blacklist entry.
    pub fn blacklist(
        &self,
        dimension: BlacklistDimension,
        ttl_ms: u64,
        reason: impl Into<String>,
        origin: impl Into<String>,
        block_rpc_invoke: bool,
        now_ms: u64,
    ) -> BlacklistEntry {
        let clamped_ttl = Self::clamp_ttl_ms(ttl_ms);
        let entry = BlacklistEntry {
            dimension,
            target_display: dimension.display_spec(),
            reason: truncate_meta(reason.into()),
            origin: truncate_meta(origin.into()),
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(clamped_ttl),
            block_rpc_invoke,
            hits: 0,
            evicted_count: 0,
        };
        let mut guard = self.state.write();
        guard.prune_expired(now_ms);
        guard.insert_entry(entry.clone());
        self.active_entries
            .store(guard.total_len(), Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        entry
    }

    /// Updates the recorded `evicted_count` for an active entry after mempool eviction.
    pub fn add_evicted_count(&self, dimension: &BlacklistDimension, evicted: usize) {
        if evicted == 0 {
            return;
        }
        let mut guard = self.state.write();
        let slot = match dimension {
            BlacklistDimension::TxHash(h) => guard.tx_hashes.get_mut(h),
            BlacklistDimension::Sender(s) => guard.senders.get_mut(s),
            BlacklistDimension::ScriptHash(s) => guard.script_hashes.get_mut(s),
            BlacklistDimension::TargetContract(c) => guard.target_contracts.get_mut(c),
        };
        if let Some(entry) = slot {
            entry.evicted_count = entry.evicted_count.saturating_add(evicted);
        }
    }

    /// Removes an entry from the firewall, returning `true` if it was present.
    pub fn unblacklist(&self, dimension: &BlacklistDimension) -> bool {
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return false;
        }
        let mut guard = self.state.write();
        let removed = match dimension {
            BlacklistDimension::TxHash(h) => guard.tx_hashes.remove(h).is_some(),
            BlacklistDimension::Sender(s) => guard.senders.remove(s).is_some(),
            BlacklistDimension::ScriptHash(s) => guard.script_hashes.remove(s).is_some(),
            BlacklistDimension::TargetContract(c) => guard.target_contracts.remove(c).is_some(),
        };
        if removed {
            self.active_entries
                .store(guard.total_len(), Ordering::Release);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        removed
    }

    /// Fast hash-only check used on P2P `Inv` announcements.
    #[must_use]
    pub fn is_tx_hash_blacklisted(&self, hash: &UInt256, now_ms: u64) -> bool {
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return false;
        }
        let guard = self.state.read();
        guard
            .holds
            .get(hash)
            .is_some_and(|hold| hold.is_active_at(now_ms))
            || guard
                .tx_hashes
                .get(hash)
                .is_some_and(|entry| entry.expires_at_ms > now_ms)
    }

    /// Checks a transaction against all four blacklist dimensions.
    ///
    /// Returns `None` in one atomic load when the firewall is empty.
    #[must_use]
    pub fn check_transaction(&self, tx: &Transaction, now_ms: u64) -> Option<BlacklistMatch> {
        self.match_transaction(tx, now_ms, true)
    }

    /// Inspect the current disposition after admission without recording
    /// another blocked attempt. Uses the same precedence as the ingress gate.
    #[must_use]
    pub fn inspect_transaction(&self, tx: &Transaction, now_ms: u64) -> Option<BlacklistMatch> {
        self.match_transaction(tx, now_ms, false)
    }

    fn match_transaction(
        &self,
        tx: &Transaction,
        now_ms: u64,
        count_hit: bool,
    ) -> Option<BlacklistMatch> {
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return None;
        }
        let guard = self.state.read();
        let hash = tx.try_hash().ok();
        if let Some(hash) = hash
            && let Some(hold) = guard.holds.get(&hash)
            && hold.is_active_at(now_ms)
        {
            let matched = BlacklistMatch::from(&hold.entry);
            if !count_hit {
                return Some(matched);
            }
            let id = hold.id;
            drop(guard);
            self.hits_total.fetch_add(1, Ordering::Relaxed);
            if let Some(mut state) = self.state.try_write()
                && let Some(current) = state.holds.get_mut(&hash)
                && current.id == id
            {
                current.entry.hits = current.entry.hits.saturating_add(1);
            }
            return Some(matched);
        }
        let matched_dim = if let Some(hash) = hash
            && guard
                .tx_hashes
                .get(&hash)
                .is_some_and(|e| e.expires_at_ms > now_ms)
        {
            Some(BlacklistDimension::TxHash(hash))
        } else if !guard.senders.is_empty()
            && let Some(sender) = MemoryPool::effective_sender(tx)
            && guard
                .senders
                .get(&sender)
                .is_some_and(|e| e.expires_at_ms > now_ms)
        {
            Some(BlacklistDimension::Sender(sender))
        } else if !guard.script_hashes.is_empty()
            && let Some(sh) = {
                let sh = script_sha256(tx.script());
                guard
                    .script_hashes
                    .get(&sh)
                    .is_some_and(|e| e.expires_at_ms > now_ms)
                    .then_some(sh)
            }
        {
            Some(BlacklistDimension::ScriptHash(sh))
        } else if !guard.target_contracts.is_empty() {
            extract_called_contracts(tx.script())
                .into_iter()
                .find_map(|c| {
                    guard
                        .target_contracts
                        .get(&c)
                        .filter(|e| e.expires_at_ms > now_ms)
                        .map(|_| BlacklistDimension::TargetContract(c))
                })
        } else {
            None
        };

        // A concurrent explicit policy still takes precedence over a local timeout.
        let Some(dim) = matched_dim else {
            let lease = guard.witness_bans.find(&hash?, tx, now_ms)?.clone();
            drop(guard);
            if count_hit {
                self.record_witness_hit(&lease);
            }
            return Some(BlacklistMatch::from(&lease));
        };
        let matched = match dim {
            BlacklistDimension::TxHash(h) => guard.tx_hashes.get(&h).map(BlacklistMatch::from),
            BlacklistDimension::Sender(s) => guard.senders.get(&s).map(BlacklistMatch::from),
            BlacklistDimension::ScriptHash(s) => {
                guard.script_hashes.get(&s).map(BlacklistMatch::from)
            }
            BlacklistDimension::TargetContract(c) => {
                guard.target_contracts.get(&c).map(BlacklistMatch::from)
            }
        }?;
        drop(guard);

        if count_hit {
            self.record_hit(&dim);
        }
        Some(matched)
    }

    /// Checks a raw script submitted to read-only RPC invocation (`invokescript` /
    /// `invokefunction`) against active `ScriptHash` / `TargetContract` rules that
    /// opt into `block_rpc_invoke`.
    #[must_use]
    pub fn check_script_invocation(&self, script: &[u8], now_ms: u64) -> Option<BlacklistMatch> {
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return None;
        }
        let guard = self.state.read();
        if guard.script_hashes.is_empty() && guard.target_contracts.is_empty() {
            return None;
        }
        let matched_dim = if !guard.script_hashes.is_empty() {
            let sh = script_sha256(script);
            if guard
                .script_hashes
                .get(&sh)
                .is_some_and(|e| e.block_rpc_invoke && e.expires_at_ms > now_ms)
            {
                Some(BlacklistDimension::ScriptHash(sh))
            } else {
                None
            }
        } else {
            None
        }
        .or_else(|| {
            if guard.target_contracts.is_empty() {
                return None;
            }
            extract_called_contracts(script).into_iter().find_map(|c| {
                guard
                    .target_contracts
                    .get(&c)
                    .filter(|e| e.block_rpc_invoke && e.expires_at_ms > now_ms)
                    .map(|_| BlacklistDimension::TargetContract(c))
            })
        })?;

        let matched = match matched_dim {
            BlacklistDimension::ScriptHash(s) => {
                guard.script_hashes.get(&s).map(BlacklistMatch::from)
            }
            BlacklistDimension::TargetContract(c) => {
                guard.target_contracts.get(&c).map(BlacklistMatch::from)
            }
            _ => None,
        }?;
        drop(guard);

        self.record_hit(&matched_dim);
        Some(matched)
    }

    fn record_hit(&self, dim: &BlacklistDimension) {
        self.hits_total.fetch_add(1, Ordering::Relaxed);
        if let Some(mut guard) = self.state.try_write() {
            let entry = match dim {
                BlacklistDimension::TxHash(h) => guard.tx_hashes.get_mut(h),
                BlacklistDimension::Sender(s) => guard.senders.get_mut(s),
                BlacklistDimension::ScriptHash(s) => guard.script_hashes.get_mut(s),
                BlacklistDimension::TargetContract(c) => guard.target_contracts.get_mut(c),
            };
            if let Some(e) = entry {
                e.hits = e.hits.saturating_add(1);
            }
        }
    }

    /// Records a deterministic anomaly strike for a bytecode fingerprint.
    ///
    /// When `auto_strike_enabled` is true and strikes in the rolling 60-second
    /// window reach `threshold` (minimum 1), installs a bounded TTL blacklist entry.
    pub fn record_script_anomaly_strike(
        &self,
        script_hash: [u8; 32],
        reason: impl Into<String>,
        now_ms: u64,
        threshold: usize,
    ) -> Option<BlacklistEntry> {
        if !self.auto_strike_enabled.load(Ordering::Acquire) {
            return None;
        }
        let needed = threshold.max(1);
        let mut guard = self.state.write();
        guard.prune_expired(now_ms);
        if guard
            .script_hashes
            .get(&script_hash)
            .is_some_and(|e| e.expires_at_ms > now_ms)
        {
            return None;
        }
        let count = FirewallState::record_strike(&mut guard.script_strikes, script_hash, now_ms);
        if count < needed {
            return None;
        }
        guard.script_strikes.remove(&script_hash);
        if guard.pending_offending_scripts.len() < MAX_PENDING_OFFENDERS
            && !guard.pending_offending_scripts.contains(&script_hash)
        {
            guard.pending_offending_scripts.push_back(script_hash);
        }
        let entry = BlacklistEntry {
            dimension: BlacklistDimension::ScriptHash(script_hash),
            target_display: BlacklistDimension::ScriptHash(script_hash).display_spec(),
            reason: truncate_meta(reason.into()),
            origin: "auto_strike".to_owned(),
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(DEFAULT_AUTO_STRIKE_TTL_MS),
            block_rpc_invoke: false,
            hits: 0,
            evicted_count: 0,
        };
        guard.insert_entry(entry.clone());
        self.active_entries
            .store(guard.total_len(), Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        Some(entry)
    }

    /// Records a deterministic anomaly strike for an effective sender.
    pub fn record_sender_anomaly_strike(
        &self,
        sender: UInt160,
        reason: impl Into<String>,
        now_ms: u64,
        threshold: usize,
    ) -> Option<BlacklistEntry> {
        if !self.auto_strike_enabled.load(Ordering::Acquire) {
            return None;
        }
        let needed = threshold.max(1);
        let mut guard = self.state.write();
        guard.prune_expired(now_ms);
        if guard
            .senders
            .get(&sender)
            .is_some_and(|e| e.expires_at_ms > now_ms)
        {
            return None;
        }
        let count = FirewallState::record_strike(&mut guard.sender_strikes, sender, now_ms);
        if count < needed {
            return None;
        }
        guard.sender_strikes.remove(&sender);
        if guard.pending_offending_senders.len() < MAX_PENDING_OFFENDERS
            && !guard.pending_offending_senders.contains(&sender)
        {
            guard.pending_offending_senders.push_back(sender);
        }
        let entry = BlacklistEntry {
            dimension: BlacklistDimension::Sender(sender),
            target_display: BlacklistDimension::Sender(sender).display_spec(),
            reason: truncate_meta(reason.into()),
            origin: "auto_strike".to_owned(),
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(DEFAULT_AUTO_STRIKE_TTL_MS),
            block_rpc_invoke: false,
            hits: 0,
            evicted_count: 0,
        };
        guard.insert_entry(entry.clone());
        self.active_entries
            .store(guard.total_len(), Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        Some(entry)
    }

    /// Non-blocking sender strike signal intended for the mempool admission tap.
    ///
    /// Uses `try_write()` so it can never deadlock while the mempool lock is held.
    /// Records the sender into the pending offender queue once `threshold` strikes
    /// accumulate inside `STRIKE_WINDOW_MS`, leaving enforcement policy to OODA.
    pub fn try_record_sender_strike_signal(&self, sender: UInt160, now_ms: u64, threshold: usize) {
        let Some(mut guard) = self.state.try_write() else {
            return;
        };
        let count = FirewallState::record_strike(&mut guard.sender_strikes, sender, now_ms);
        if count >= threshold.max(1) {
            guard.sender_strikes.remove(&sender);
            if guard.pending_offending_senders.len() < MAX_PENDING_OFFENDERS
                && !guard.pending_offending_senders.contains(&sender)
            {
                guard.pending_offending_senders.push_back(sender);
            }
        }
    }

    /// Drains pending sender and script offenders flagged by rolling strike windows.
    #[must_use]
    pub fn drain_pending_offenders(&self) -> (Vec<String>, Vec<String>) {
        let Some(mut guard) = self.state.try_write() else {
            return (Vec::new(), Vec::new());
        };
        let senders = guard
            .pending_offending_senders
            .drain(..)
            .map(|s| s.to_string())
            .collect();
        let scripts = guard
            .pending_offending_scripts
            .drain(..)
            .map(neo_cryptography::Hex::encode)
            .collect();
        (senders, scripts)
    }

    /// Removes all expired blacklist entries and returns how many were pruned.
    pub fn prune_expired(&self, now_ms: u64) -> usize {
        if self.active_count() == 0 && !self.pending_witness.load(Ordering::Acquire) {
            return 0;
        }
        let mut guard = self.state.write();
        let removed = guard.prune_expired(now_ms);
        self.pending_witness
            .store(guard.witness_bans.has_pending(), Ordering::Release);
        if removed > 0 {
            self.active_entries
                .store(guard.total_len(), Ordering::Release);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        removed
    }

    /// Prunes blacklisted transaction hashes that were included in a committed canonical block.
    pub fn prune_committed_hashes<'a>(
        &self,
        hashes: impl IntoIterator<Item = &'a UInt256>,
    ) -> usize {
        self.prune_confirmed(None, hashes)
    }

    /// Called only after successful persistence. Even empty blocks advance the
    /// expiry height, including when all transactions have already left the pool.
    pub(crate) fn prune_committed_blocks(&self, blocks: &[Arc<Block>]) -> usize {
        if self.active_count() == 0 && !self.pending_witness.load(Ordering::Acquire) {
            return 0;
        }
        let Some(tip) = blocks.last() else {
            return 0;
        };
        // Compute hashes outside the firewall lock, just as for a single block.
        let hashes: Vec<_> = blocks
            .iter()
            .flat_map(|block| &block.transactions)
            .map(Transaction::hash)
            .collect();
        self.prune_confirmed(Some(tip.index()), &hashes)
    }

    fn prune_confirmed<'a>(
        &self,
        height: Option<u32>,
        hashes: impl IntoIterator<Item = &'a UInt256>,
    ) -> usize {
        if self.active_count() == 0 && !self.pending_witness.load(Ordering::Acquire) {
            return 0;
        }
        let mut guard = self.state.write();
        if guard.tx_hashes.is_empty()
            && guard.holds.is_empty()
            && guard.witness_bans.len() == 0
            && !guard.witness_bans.has_pending()
        {
            return 0;
        }
        let before = guard.total_len();
        if let Some(height) = height {
            guard.holds.retain(|_, hold| {
                hold.expires_at_block()
                    .is_none_or(|deadline| height < deadline)
            });
        }
        for hash in hashes {
            guard.holds.remove(hash);
            guard.tx_hashes.remove(hash);
            guard.witness_bans.confirm(hash);
        }
        self.pending_witness
            .store(guard.witness_bans.has_pending(), Ordering::Release);
        let removed = before - guard.total_len();
        if removed > 0 {
            self.active_entries
                .store(guard.total_len(), Ordering::Release);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        removed
    }

    /// Hash, sender, script and contract rules. Signed-only cooldowns are
    /// returned separately by [`Self::witness_bans`], never as hash bans.
    #[must_use]
    pub fn snapshot_active(&self, now_ms: u64) -> Vec<BlacklistEntry> {
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return Vec::new();
        }
        let mut guard = self.state.write();
        let removed = guard.prune_expired(now_ms);
        if removed > 0 {
            self.active_entries
                .store(guard.total_len(), Ordering::Release);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        let mut out = Vec::with_capacity(guard.total_len());
        out.extend(guard.holds.values().map(|hold| hold.entry.clone()));
        out.extend(guard.tx_hashes.values().cloned());
        out.extend(guard.senders.values().cloned());
        out.extend(guard.script_hashes.values().cloned());
        out.extend(guard.target_contracts.values().cloned());
        out.sort_by_key(|e| (e.expires_at_ms, e.created_at_ms));
        out
    }
}

/// Computes the canonical SHA-256 fingerprint of raw NeoVM script bytes.
#[must_use]
pub fn script_sha256(script: &[u8]) -> [u8; 32] {
    Crypto::sha256(script)
}

/// Walks NeoVM bytecode by instruction boundaries and collects 20-byte hashes
/// pushed by genuine `PUSHDATA1`, `PUSHDATA2`, or `PUSHDATA4` instructions.
#[must_use]
pub fn extract_called_contracts(script: &[u8]) -> Vec<UInt160> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < script.len() {
        let Ok(opcode) = OpCode::try_from(script[i]) else {
            break;
        };
        let prefix = opcode.operand_prefix();
        if prefix > 0 {
            let start = i + 1;
            let Some(data_start) = start.checked_add(prefix) else {
                break;
            };
            if data_start > script.len() {
                break;
            }
            let len = match prefix {
                1 => script[start] as usize,
                2 => u16::from_le_bytes([script[start], script[start + 1]]) as usize,
                4 => u32::from_le_bytes([
                    script[start],
                    script[start + 1],
                    script[start + 2],
                    script[start + 3],
                ]) as usize,
                _ => break,
            };
            let Some(next) = data_start.checked_add(len) else {
                break;
            };
            if next > script.len() {
                break;
            }
            if matches!(
                opcode,
                OpCode::PUSHDATA1 | OpCode::PUSHDATA2 | OpCode::PUSHDATA4
            ) && len == 20
            {
                let mut arr = [0u8; 20];
                arr.copy_from_slice(&script[data_start..next]);
                let hash = UInt160::from(arr);
                if seen.insert(hash) {
                    out.push(hash);
                }
            }
            i = next;
        } else {
            let Some(next) = (i + 1).checked_add(opcode.operand_size()) else {
                break;
            };
            if next > script.len() {
                break;
            }
            i = next;
        }
    }
    out
}

fn truncate_meta(mut s: String) -> String {
    if s.len() > MAX_META_LEN {
        let mut end = MAX_META_LEN;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::HoldDuration::Timed;
    use super::*;
    use neo_protocol::payloads::{Signer, Witness};
    use neo_vm::ScriptBuilder;

    fn make_tx(sender: UInt160, script: Vec<u8>, nonce: u32) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_valid_until_block(100);
        tx.set_script(script);
        tx.add_signer(Signer::new(
            sender,
            neo_primitives::WitnessScope::CALLED_BY_ENTRY,
        ));
        tx.add_witness(Witness::new());
        tx
    }

    #[test]
    fn operator_lease_is_private_bounded_and_independent_of_automatic_rules() {
        let fw = TxAnomalyFirewall::new();
        let tx = std::sync::Arc::new(make_tx(
            UInt160::from([1u8; 20]),
            vec![OpCode::RET as u8],
            4,
        ));
        let hash = tx.hash();
        let dim = BlacklistDimension::TxHash(hash);
        for ttl in [4_999, 900_001, u64::MAX] {
            assert!(
                fw.install_hold(tx.clone(), true, "review", Timed(ttl), 1000)
                    .is_err()
            );
        }
        for note in ["", "  ", "two\nlines", &"a".repeat(257)] {
            assert!(
                fw.install_hold(tx.clone(), true, note, Timed(5000), 1000)
                    .is_err()
            );
        }
        assert_eq!(fw.active_count(), 0);
        let a = fw
            .install_hold(tx.clone(), true, "private note", Timed(5000), 1000)
            .unwrap();
        assert_eq!(a.expires_at_ms(), Some(6000));
        assert_eq!(a.expires_at_block(), None);
        let revision = fw.revision();
        assert!(fw.operator_hold(&UInt256::zero(), 5999).is_none());
        assert!(fw.operator_hold(&hash, 6000).is_none());
        let observed = fw.operator_hold(&hash, 5999).unwrap();
        assert_eq!(observed.id, a.id);
        assert_eq!(observed.entry.hits, 0);
        assert_eq!(fw.revision(), revision);
        let matched = fw.check_transaction(&tx, 5999).unwrap();
        assert_ne!(matched.reason, "private note");
        assert_eq!(fw.operator_holds(5999)[0].entry.hits, 1);
        assert!(fw.check_transaction(&tx, 6000).is_none());
        assert!(fw.operator_holds(6000).is_empty());
        assert!(fw.take_hold(&hash, a.id, 6000).is_none());
        let b = fw
            .install_hold(tx.clone(), false, "review again", Timed(900_000), 6000)
            .unwrap();
        assert!(fw.take_hold(&hash, a.id, 6000).is_none());
        assert!(!fw.unblacklist(&dim));
        assert!(fw.is_tx_hash_blacklisted(&hash, 6000));
        fw.blacklist(dim, 10_000, "automatic", "test", false, 6100);
        assert_eq!(fw.active_count(), 2);
        assert!(fw.take_hold(&hash, b.id, 6101).is_some());
        assert_eq!(fw.check_transaction(&tx, 6101).unwrap().reason, "automatic");
        fw.install_hold(tx, true, "recheck", Timed(5000), 6200)
            .unwrap();
        assert_eq!(fw.prune_committed_hashes([&hash]), 2);
        assert_eq!(fw.active_count(), 0);
        assert!(fw.operator_holds(6200).is_empty());
    }

    #[test]
    fn operator_hold_until_expiry_requires_a_live_pooled_transaction_and_matching_id() {
        let mut pool = MemoryPool::new(&neo_protocol::ProtocolSettings::default());
        let firewall = Arc::new(TxAnomalyFirewall::new());
        pool.set_tx_firewall(Some(firewall.clone()));
        let tx = make_tx(UInt160::zero(), vec![OpCode::RET as u8], 1);
        let hash = tx.hash();
        assert!(
            pool.hold_transaction_until_expiry(&hash, "review", 99, 0)
                .is_err()
        );
        assert!(pool.insert_unverified(tx.clone()));
        for height in [100, 101, u32::MAX] {
            assert!(
                pool.hold_transaction_until_expiry(&hash, "review", height, 0)
                    .is_err()
            );
        }
        assert!(
            pool.hold_transaction_until_expiry(&hash, "", 99, 0)
                .is_err()
        );
        assert!(pool.contains_key(&hash));
        assert_eq!(firewall.active_count(), 0);
        let hold = pool
            .hold_transaction_until_expiry(&hash, "operator note", 99, 0)
            .unwrap();
        assert_eq!(hold.expires_at_ms(), None);
        assert_eq!(hold.expires_at_block(), Some(100));
        assert!(!pool.contains_key(&hash));
        assert!(!hold.was_verified);
        assert_eq!(firewall.prune_expired(u64::MAX), 0);
        assert!(firewall.is_tx_hash_blacklisted(&hash, u64::MAX));
        let matched = firewall.check_transaction(&tx, u64::MAX).unwrap();
        assert_ne!(matched.reason, hold.note);
        assert_eq!(matched.expires_at_ms, 0);
        assert_eq!(firewall.snapshot_active(u64::MAX).len(), 1);
        assert_eq!(firewall.operator_holds(u64::MAX)[0].entry.hits, 1);
        assert_eq!(firewall.operator_hold(&hash, u64::MAX).unwrap().id, hold.id);
        assert!(firewall.take_hold(&hash, hold.id + 1, u64::MAX).is_none());
        let released = firewall.take_hold(&hash, hold.id, u64::MAX).unwrap();
        assert!(Arc::ptr_eq(&hold.transaction, &released.transaction));
        assert!(firewall.operator_hold(&hash, u64::MAX).is_none());
        assert!(!firewall.is_tx_hash_blacklisted(&hash, u64::MAX));
    }

    #[test]
    fn height_deadline_prunes_only_the_operator_rule_even_at_maximum_height() {
        let fw = TxAnomalyFirewall::new();
        let mut tx = make_tx(UInt160::zero(), vec![OpCode::RET as u8], 1);
        tx.set_valid_until_block(u32::MAX);
        let hash = tx.hash();
        let hold = fw
            .install_hold(
                Arc::new(tx.clone()),
                true,
                "operator note",
                HoldDuration::UntilExpiry {
                    current_height: u32::MAX - 1,
                },
                0,
            )
            .unwrap();
        fw.blacklist(
            BlacklistDimension::TxHash(hash),
            5000,
            "rule",
            "automatic",
            false,
            0,
        );
        assert_eq!(fw.prune_confirmed(Some(u32::MAX - 1), []), 0);
        assert_eq!(fw.operator_holds(0)[0].expires_at_block(), Some(u32::MAX));
        assert_eq!(fw.prune_confirmed(Some(u32::MAX), []), 1);
        assert!(fw.take_hold(&hash, hold.id, 0).is_none());
        assert_eq!(fw.check_transaction(&tx, 4999).unwrap().reason, "rule");
        assert_eq!(fw.prune_expired(5000), 1);
    }

    #[test]
    fn timed_firewall_entries_and_matches_keep_the_existing_serde_layout() {
        let fw = TxAnomalyFirewall::new();
        let tx = make_tx(UInt160::zero(), vec![OpCode::RET as u8], 1);
        let dimension = BlacklistDimension::TxHash(tx.hash());
        let entry = fw.blacklist(dimension, 5000, "rule", "automatic", false, 0);
        let expected = serde_json::json!({
            "dimension": dimension,
            "target_display": dimension.display_spec(),
            "reason": "rule", "origin": "automatic", "created_at_ms": 0, "expires_at_ms": 5000,
            "block_rpc_invoke": false, "hits": 0, "evicted_count": 0
        });
        assert_eq!(serde_json::to_value(&entry).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<BlacklistEntry>(expected).unwrap(),
            entry
        );
        let matched = fw.check_transaction(&tx, 4999).unwrap();
        let expected = serde_json::json!({
            "dimension": dimension,
            "target_display": dimension.display_spec(),
            "reason": "rule", "origin": "automatic", "expires_at_ms": 5000
        });
        assert_eq!(serde_json::to_value(&matched).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<BlacklistMatch>(expected).unwrap(),
            matched
        );
        assert_eq!(fw.prune_expired(5000), 1);
    }

    #[test]
    fn operator_queue_rejects_overflow_without_evicting_another_transaction() {
        let mut pool = MemoryPool::new(&neo_protocol::ProtocolSettings::default());
        let firewall = std::sync::Arc::new(TxAnomalyFirewall::new());
        pool.set_tx_firewall(Some(firewall.clone()));
        for i in 0..=MAX_OPERATOR_HOLDS {
            let tx = make_tx(UInt160::from([2u8; 20]), vec![OpCode::RET as u8], i as u32);
            let hash = tx.hash();
            assert!(pool.insert_unverified(tx));
            let result = if i.is_multiple_of(2) {
                pool.hold_transaction_until_expiry(&hash, "review", 0, 42)
            } else {
                pool.hold_transaction(&hash, "review", 5000, 42)
            };
            if i == MAX_OPERATOR_HOLDS {
                assert!(result.is_err());
                assert!(pool.hold_transaction(&hash, "review", 5000, 42).is_err());
                assert!(pool.contains_key(&hash));
                assert!(!firewall.is_tx_hash_blacklisted(&hash, 42));
                assert_eq!(firewall.prune_expired(5042), MAX_OPERATOR_HOLDS / 2);
                assert!(pool.hold_transaction(&hash, "review", 5000, 5042).is_ok());
            } else {
                assert!(!result.unwrap().was_verified);
                assert!(!pool.contains_key(&hash));
            }
        }
        assert_eq!(firewall.active_count(), MAX_OPERATOR_HOLDS / 2 + 1);
    }

    #[test]
    fn empty_firewall_fast_path_returns_none() {
        let fw = TxAnomalyFirewall::new();
        let tx = make_tx(UInt160::from([1u8; 20]), vec![OpCode::RET as u8], 1);
        assert!(fw.check_transaction(&tx, 1_000).is_none());
        assert!(!fw.is_tx_hash_blacklisted(&tx.hash(), 1_000));
        assert!(fw.check_script_invocation(tx.script(), 1_000).is_none());
    }

    #[test]
    fn matches_all_four_dimensions_and_prunes_committed_hashes() {
        let fw = TxAnomalyFirewall::new();
        let contract = UInt160::from([0xAA; 20]);
        let mut sb = ScriptBuilder::new();
        sb.emit_push_byte_array(&contract.to_array());
        sb.emit_opcode(OpCode::RET);
        let script = sb.to_array();
        let sh = script_sha256(&script);

        let sender = UInt160::from([0x11; 20]);
        let tx1 = make_tx(sender, script.clone(), 1);
        let tx2 = make_tx(UInt160::from([0x22; 20]), script.clone(), 2);

        fw.blacklist(
            BlacklistDimension::TxHash(tx1.hash()),
            30_000,
            "poison",
            "test",
            false,
            1_000,
        );
        assert!(fw.is_tx_hash_blacklisted(&tx1.hash(), 1_500));
        assert_eq!(fw.prune_committed_hashes([&tx1.hash()]), 1);
        assert!(!fw.is_tx_hash_blacklisted(&tx1.hash(), 1_500));

        fw.blacklist(
            BlacklistDimension::Sender(sender),
            30_000,
            "sender flood",
            "test",
            false,
            1_000,
        );
        assert!(matches!(
            fw.check_transaction(&tx1, 2_000).map(|m| m.dimension),
            Some(BlacklistDimension::Sender(s)) if s == sender
        ));
        assert!(fw.check_transaction(&tx2, 2_000).is_none());

        fw.blacklist(
            BlacklistDimension::ScriptHash(sh),
            30_000,
            "toxic script",
            "test",
            true,
            1_000,
        );
        assert!(matches!(
            fw.check_transaction(&tx2, 2_000).map(|m| m.dimension),
            Some(BlacklistDimension::ScriptHash(h)) if h == sh
        ));
        assert!(fw.check_script_invocation(&script, 2_000).is_some());
        assert!(fw.unblacklist(&BlacklistDimension::ScriptHash(sh)));

        fw.blacklist(
            BlacklistDimension::TargetContract(contract),
            30_000,
            "abused contract",
            "test",
            true,
            1_000,
        );
        assert!(matches!(
            fw.check_transaction(&tx2, 2_000).map(|m| m.dimension),
            Some(BlacklistDimension::TargetContract(c)) if c == contract
        ));
        assert!(fw.check_script_invocation(&script, 2_000).is_some());
        assert!(fw.check_transaction(&tx2, 40_000).is_none());
        assert_eq!(fw.prune_expired(40_000), 2);
        assert_eq!(fw.active_count(), 0);
    }

    #[test]
    fn script_strike_tracker_auto_blacklists_at_threshold() {
        let fw = TxAnomalyFirewall::new();
        let sh = [0x42; 32];
        assert!(
            fw.record_script_anomaly_strike(sh, "timeout", 1_000, 3)
                .is_none()
        );
        assert!(
            fw.record_script_anomaly_strike(sh, "timeout", 2_000, 3)
                .is_none()
        );
        let entry = fw
            .record_script_anomaly_strike(sh, "timeout", 3_000, 3)
            .expect("third strike should blacklist");
        assert_eq!(entry.dimension, BlacklistDimension::ScriptHash(sh));
        assert_eq!(entry.origin, "auto_strike");
    }

    #[test]
    fn spec_round_trips_all_dimensions() {
        let dims = [
            BlacklistDimension::TxHash(UInt256::from([0x01; 32])),
            BlacklistDimension::Sender(UInt160::from([0x02; 20])),
            BlacklistDimension::ScriptHash([0x03; 32]),
            BlacklistDimension::TargetContract(UInt160::from([0x04; 20])),
        ];
        for dim in dims {
            let parsed = BlacklistDimension::parse_spec(&dim.display_spec()).unwrap();
            assert_eq!(parsed, dim);
        }
    }

    #[test]
    fn test_extract_contracts_pushdata2_and_4() {
        let c1 = [0x11u8; 20];
        let c2 = [0x22u8; 20];
        let c3 = [0x33u8; 20];
        let mut script = Vec::new();
        script.extend_from_slice(&[OpCode::PUSHDATA1 as u8, 0x14]);
        script.extend_from_slice(&c1);
        script.extend_from_slice(&[OpCode::PUSHDATA2 as u8, 0x14, 0x00]);
        script.extend_from_slice(&c2);
        // Duplicate c2 via PUSHDATA4 should dedup; c3 should be included.
        script.extend_from_slice(&[OpCode::PUSHDATA4 as u8, 0x14, 0x00, 0x00, 0x00]);
        script.extend_from_slice(&c2);
        script.extend_from_slice(&[OpCode::PUSHDATA4 as u8, 0x14, 0x00, 0x00, 0x00]);
        script.extend_from_slice(&c3);
        let found = extract_called_contracts(&script);
        assert_eq!(
            found,
            vec![UInt160::from(c1), UInt160::from(c2), UInt160::from(c3)]
        );
    }

    #[test]
    fn test_extract_called_contracts_ignores_embedded_data() {
        let decoy = [0x44u8; 20];
        let target = [0x55u8; 20];
        // Decoy inside a 22-byte PUSHDATA1 literal must not trigger a false positive.
        let mut fp = vec![OpCode::PUSHDATA1 as u8, 22, OpCode::PUSHDATA1 as u8, 0x14];
        fp.extend_from_slice(&decoy);
        assert!(extract_called_contracts(&fp).is_empty());

        // Prefixed 2-byte dummy literal containing [PUSHDATA1, 0x14] must not mask target.
        let mut bypass = vec![
            OpCode::PUSHDATA1 as u8,
            0x02,
            OpCode::PUSHDATA1 as u8,
            0x14,
            OpCode::DROP as u8,
            OpCode::PUSHDATA1 as u8,
            0x14,
        ];
        bypass.extend_from_slice(&target);
        assert_eq!(
            extract_called_contracts(&bypass),
            vec![UInt160::from(target)]
        );
    }
}
