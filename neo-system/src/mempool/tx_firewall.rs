//! Pre-consensus multi-dimensional anomalous transaction firewall.
//!
//! Blocks abusive or toxic unconfirmed transactions across mempool admission,
//! P2P ingress, RPC submission/invocation, and local primary block proposals
//! using TTL-leased rules keyed by:
//!
//! 1. Transaction hash (`TxHash(UInt256)`)
//! 2. Effective sender (`Sender(UInt160)` — Notary-aware via `MemoryPool::effective_sender`)
//! 3. Bytecode fingerprint (`ScriptHash([u8; 32])` = SHA-256 of `tx.script()`)
//! 4. Called target contract (`TargetContract(UInt160)` extracted statically from bytecode)
//!
//! # Consensus boundary
//!
//! This firewall is strictly **pre-consensus**. Canonical block validation and
//! persistence (`verify_block_for_persistence`, `persist_block_arc`,
//! `persist_block_batch_arcs`, `.acc` import) MUST never consult it. Committed
//! transaction hashes are pruned via [`TxAnomalyFirewall::prune_committed_hashes`].

use crate::mempool::MemoryPool;
use neo_cryptography::Crypto;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::Transaction;
use neo_vm::OpCode;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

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

/// Active TTL-leased entry stored inside [`TxAnomalyFirewall`].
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
    /// Entry expiry time (Unix milliseconds).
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
    /// Reason recorded on the matched entry.
    pub reason: String,
    /// Origin recorded on the matched entry.
    pub origin: String,
    /// Expiry time of the matched entry (Unix milliseconds).
    pub expires_at_ms: u64,
}

impl From<&BlacklistEntry> for BlacklistMatch {
    fn from(entry: &BlacklistEntry) -> Self {
        Self {
            dimension: entry.dimension,
            target_display: entry.target_display.clone(),
            reason: entry.reason.clone(),
            origin: entry.origin.clone(),
            expires_at_ms: entry.expires_at_ms,
        }
    }
}

#[derive(Debug, Default)]
struct FirewallState {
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
        let mut removed = 0;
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
        stamps.push_back(now_ms);
        stamps.len()
    }
}

/// Thread-safe, TTL-bounded pre-consensus anomaly firewall with lock-free empty fast path.
#[derive(Debug)]
pub struct TxAnomalyFirewall {
    active_entries: AtomicUsize,
    revision: AtomicU64,
    hits_total: AtomicU64,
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
            revision: AtomicU64::new(0),
            hits_total: AtomicU64::new(0),
            auto_strike_enabled: AtomicBool::new(true),
            state: RwLock::new(FirewallState::default()),
        }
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
            .tx_hashes
            .get(hash)
            .is_some_and(|entry| entry.expires_at_ms > now_ms)
    }

    /// Checks a transaction against all four blacklist dimensions.
    ///
    /// Returns `None` in one atomic load when the firewall is empty.
    #[must_use]
    pub fn check_transaction(&self, tx: &Transaction, now_ms: u64) -> Option<BlacklistMatch> {
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return None;
        }
        let guard = self.state.read();
        let matched_dim = if let Ok(hash) = tx.try_hash()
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
        } else if !guard.script_hashes.is_empty() && {
            let sh = script_sha256(tx.script());
            guard
                .script_hashes
                .get(&sh)
                .is_some_and(|e| e.expires_at_ms > now_ms)
        } {
            Some(BlacklistDimension::ScriptHash(script_sha256(tx.script())))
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

        let dim = matched_dim?;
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

        self.record_hit(&dim);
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
        let needed = threshold.max(1);
        let mut guard = self.state.write();
        guard.prune_expired(now_ms);
        let count = FirewallState::record_strike(&mut guard.script_strikes, script_hash, now_ms);
        if !self.auto_strike_enabled.load(Ordering::Acquire) || count < needed {
            return None;
        }
        if guard
            .script_hashes
            .get(&script_hash)
            .is_some_and(|e| e.expires_at_ms > now_ms)
        {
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
        let needed = threshold.max(1);
        let mut guard = self.state.write();
        guard.prune_expired(now_ms);
        let count = FirewallState::record_strike(&mut guard.sender_strikes, sender, now_ms);
        if !self.auto_strike_enabled.load(Ordering::Acquire) || count < needed {
            return None;
        }
        if guard
            .senders
            .get(&sender)
            .is_some_and(|e| e.expires_at_ms > now_ms)
        {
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
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let mut guard = self.state.write();
        let removed = guard.prune_expired(now_ms);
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
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let mut guard = self.state.write();
        if guard.tx_hashes.is_empty() {
            return 0;
        }
        let mut removed = 0;
        for hash in hashes {
            if guard.tx_hashes.remove(hash).is_some() {
                removed += 1;
            }
        }
        if removed > 0 {
            self.active_entries
                .store(guard.total_len(), Ordering::Release);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        removed
    }

    /// Returns a snapshot of all live blacklist entries (after pruning expired entries).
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

/// Statically scans NeoVM bytecode for 20-byte `PUSHDATA1 0x14 <hash>` contract
/// hashes without executing the VM.
#[must_use]
pub fn extract_called_contracts(script: &[u8]) -> Vec<UInt160> {
    let pushdata1 = OpCode::PUSHDATA1 as u8;
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 22 <= script.len() {
        if script[i] == pushdata1 && script[i + 1] == 0x14 {
            let mut arr = [0u8; 20];
            arr.copy_from_slice(&script[i + 2..i + 22]);
            let hash = UInt160::from(arr);
            if !out.contains(&hash) {
                out.push(hash);
            }
            i += 22;
        } else {
            i += 1;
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
}
