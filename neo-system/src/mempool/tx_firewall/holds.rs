//! Local operator holds retain only transactions actually seen in the pool.
//! Holding never changes a transaction or enters the block-validation path.

use super::*;
use neo_primitives::codec::Serializable;
use neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;

/// At most 6.25 MiB of serialized transactions. Never evict an existing
/// operator decision to make room for another one.
pub const MAX_OPERATOR_HOLDS: usize = 64;

#[derive(Debug)]
pub(crate) enum HoldDuration {
    Timed(u64),
    UntilExpiry { current_height: u32 },
}

// Keep the existing BlacklistEntry and BlacklistMatch wire layout. A TTL
// deadline is always positive, even when the clock starts at the Unix epoch.
const NO_TIME_DEADLINE: u64 = 0;

/// A temporary local hold, addressed by both hash and lease id. The original
/// transaction is only used for review and fresh, ordinary admission.
#[derive(Debug, Clone)]
pub struct OperatorHold {
    /// Revision assigned on insertion. A stale page cannot release a newer hold.
    pub id: u64,
    /// Lease details visible in firewall diagnostics, with a generic reason.
    pub entry: BlacklistEntry,
    /// Operator-supplied reason, never returned through public submission RPCs.
    pub note: String,
    /// Previously pooled transaction, including its original witnesses.
    pub transaction: Arc<Transaction>,
    /// Whether the transaction was verified when the operator blocked it.
    pub was_verified: bool,
}

impl OperatorHold {
    /// Wall-clock deadline for a timed hold, absent for a block-height hold.
    #[must_use]
    pub fn expires_at_ms(&self) -> Option<u64> {
        (self.entry.expires_at_ms != NO_TIME_DEADLINE).then_some(self.entry.expires_at_ms)
    }

    /// For a height-based hold, the deadline always comes from the pooled transaction.
    #[must_use]
    pub fn expires_at_block(&self) -> Option<u32> {
        self.expires_at_ms()
            .is_none()
            .then(|| self.transaction.valid_until_block())
    }

    // Height-based holds are pruned only by canonical completion callbacks.
    pub(super) fn is_active_at(&self, now_ms: u64) -> bool {
        self.expires_at_ms()
            .is_none_or(|deadline| now_ms < deadline)
    }
}

impl TxAnomalyFirewall {
    /// Look up a single hold without cloning the rest of the review queue,
    /// pruning expired leases or incrementing the firewall's hit counters.
    #[must_use]
    pub fn operator_hold(&self, hash: &UInt256, now_ms: u64) -> Option<OperatorHold> {
        self.state
            .read()
            .holds
            .get(hash)
            .filter(|hold| hold.is_active_at(now_ms))
            .cloned()
    }

    /// Cheap snapshot for operator review, omitting expired and committed entries.
    #[must_use]
    pub fn operator_holds(&self, now_ms: u64) -> Vec<OperatorHold> {
        self.state
            .read()
            .holds
            .values()
            .filter(|hold| hold.is_active_at(now_ms))
            .cloned()
            .collect()
    }

    pub(crate) fn install_hold(
        &self,
        transaction: Arc<Transaction>,
        was_verified: bool,
        note: &str,
        duration: HoldDuration,
        now_ms: u64,
    ) -> Result<OperatorHold, &'static str> {
        let expires_at_ms = match duration {
            HoldDuration::Timed(ttl_ms) => {
                if !(MIN_BLACKLIST_TTL_MS..=MAX_BLACKLIST_TTL_MS).contains(&ttl_ms) {
                    return Err("hold lifetime must be between 5 and 900 seconds");
                }
                now_ms.saturating_add(ttl_ms)
            }
            HoldDuration::UntilExpiry { current_height } => {
                if transaction.valid_until_block() <= current_height {
                    return Err("transaction has already expired");
                }
                NO_TIME_DEADLINE
            }
        };
        let note = note.trim();
        if note.is_empty() || note.len() > MAX_META_LEN || note.chars().any(char::is_control) {
            return Err("provide a single-line reason of at most 256 bytes");
        }
        if transaction.size() > MAX_TRANSACTION_SIZE {
            return Err("transaction exceeds the retention limit");
        }
        let hash = transaction
            .try_hash()
            .map_err(|_| "cannot compute transaction hash")?;
        let dimension = BlacklistDimension::TxHash(hash);
        let mut state = self.state.write();
        if state
            .holds
            .get(&hash)
            .is_some_and(|hold| hold.is_active_at(now_ms))
        {
            return Err("transaction is already held");
        }
        if state.holds.len() >= MAX_OPERATOR_HOLDS
            && state.holds.values().all(|hold| hold.is_active_at(now_ms))
        {
            return Err("operator hold limit reached");
        }
        state.prune_expired(now_ms);
        let hold = OperatorHold {
            id: self.revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1),
            entry: BlacklistEntry {
                dimension,
                target_display: dimension.display_spec(),
                reason: if expires_at_ms == NO_TIME_DEADLINE {
                    format!(
                        "operator hold until block {}",
                        transaction.valid_until_block()
                    )
                } else {
                    "temporary operator hold".into()
                },
                origin: "operator".into(),
                created_at_ms: now_ms,
                expires_at_ms,
                block_rpc_invoke: false,
                hits: 0,
                evicted_count: 1,
            },
            note: note.to_owned(),
            transaction,
            was_verified,
        };
        state.holds.insert(hash, hold.clone());
        self.active_entries
            .store(state.total_len(), Ordering::Release);
        Ok(hold)
    }

    pub(crate) fn take_hold(&self, hash: &UInt256, id: u64, now_ms: u64) -> Option<OperatorHold> {
        let mut state = self.state.write();
        let hold = state.holds.get(hash)?;
        if hold.id != id || !hold.is_active_at(now_ms) {
            return None;
        }
        let removed = state.holds.remove(hash);
        self.active_entries
            .store(state.total_len(), Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        removed
    }
}
