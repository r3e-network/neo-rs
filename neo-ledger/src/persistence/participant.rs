//! Canonical commit participants for the ledger persistence operation.
//!
//! A [`CommitParticipant`] unifies the two handler roles that the legacy core split
//! across `CommittingHandler` and `CommittedHandler`. Participants are registered in a
//! deterministic order and drive the commit gate:
//!
//! * **stage / precommit (step 12)** — each participant stages its derived state and
//!   votes on the commit in *registration order*. The first `Err` aborts persistence
//!   before the store commit.
//! * **reverse discard (steps 12/13/14 rollback)** — when a precommit vote or the store
//!   commit fails, the staging list is discarded in *reverse registration order*.
//!   The list records each attempt **before** the vote runs, so a participant that
//!   failed *after* writing partial staging state is discarded too.
//! * **committed (step 15a)** — after a successful store commit, every participant
//!   finalizes in registration order. This phase is infallible: it runs for all
//!   participants regardless of fast-sync gating and can never fail the pipeline.
//!   A failure of the *post-commit* runtime cache update does not roll this back:
//!   the store state is already durable.
//!
//! The canonical state-service participant (task-107) implements this trait by wrapping
//! `StateStore::update_local_state_root_from_cache` (precommit/stage),
//! `discard_staged_local_state_root` (discard) and `update_local_state_root`
//! (committed).

use super::receipt::ExecutionReceipt;
use neo_protocol::execution::Block;
use neo_storage::persistence::PersistenceDataCache;

/// Pre-commit staging view handed to a participant during step 12.
///
/// The snapshot is the base overlay accumulating the block's committed state after all
/// transaction overlays have been merged (steps 10a/11). Receipts are the pure
/// execution projections; a participant that needs the full `ApplicationExecuted`
/// schema obtains it from the `neo-system` adapter, never from the ledger.
pub struct StageContext<'a> {
    /// The canonical block being persisted.
    pub block: &'a Block,
    /// Base overlay snapshot carrying the block's merged state changes.
    pub snapshot: &'a PersistenceDataCache,
    /// Ordered pure execution receipts (OnPersist, per-transaction, PostPersist).
    pub receipts: &'a [ExecutionReceipt],
    /// Whether the pipeline is running in fast-sync mode.
    pub fast_sync: bool,
}

impl std::fmt::Debug for StageContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StageContext")
            .field("block", &self.block)
            .field("receipts", &self.receipts)
            .field("fast_sync", &self.fast_sync)
            .finish_non_exhaustive()
    }
}

impl<'a> StageContext<'a> {
    /// Height of the block being staged.
    pub fn height(&self) -> u32 {
        self.block.index()
    }
}

/// Post-commit view handed to a participant during the infallible step 15a.
#[derive(Debug)]
pub struct CommitContext<'a> {
    /// The canonical block that was committed.
    pub block: &'a Block,
    /// Whether the pipeline ran in fast-sync mode.
    pub fast_sync: bool,
}

impl<'a> CommitContext<'a> {
    /// Height of the committed block.
    pub fn height(&self) -> u32 {
        self.block.index()
    }
}

/// A canonical commit participant registered in a deterministic order.
///
/// # Error contract
///
/// [`CommitParticipant::precommit`] returns `Result<(), String>`: the `String` is the
/// participant's *own* failure message. The persistence operation lifts it verbatim
/// into [`super::error::LedgerError::ParticipantCommit`], whose `Display` reproduces the
/// message unchanged. A participant therefore preserves its exact legacy error text
/// (for example `"state service commit handler failed during committing: {err}"`) by
/// returning `err.to_string()`.
///
/// [`CommitParticipant::discard`] and [`CommitParticipant::committed`] are infallible.
pub trait CommitParticipant: Send + Sync + 'static {
    /// Fast-sync opt-in gate.
    ///
    /// Returning `true` keeps this participant active during fast-sync. Returning
    /// `false` (the default) skips [`CommitParticipant::precommit`] during fast-sync;
    /// [`CommitParticipant::committed`] still runs unconditionally (step 15a).
    fn run_during_fast_sync(&self) -> bool {
        false
    }

    /// Whether this participant inspects detailed per-transaction execution
    /// receipts during [`CommitParticipant::precommit`].
    ///
    /// Defaults to `true` for conservative parity with legacy committing
    /// handlers. Participants that only consume state-cache mutations (such as
    /// state root calculation) may return `false` so fast-sync and headless
    /// sync skip materializing `ApplicationExecuted` payloads and logs.
    fn needs_execution_receipts(&self) -> bool {
        true
    }

    /// Whether this participant requires pending `LedgerContract` writes to be
    /// visible through snapshot reads during [`CommitParticipant::precommit`].
    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        true
    }

    /// Whether this participant reads the runtime committed-block cache
    /// inside [`CommitParticipant::committed`].
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        true
    }

    /// Registration-order stage + precommit vote (step 12).
    ///
    /// `Err(message)` aborts persistence before the store commit and triggers reverse
    /// discard of the staging list, **including this participant**: an earlier step of
    /// this same call may already have written staging state that must be unwound.
    fn precommit(&self, context: &StageContext<'_>) -> Result<(), String>;

    /// Reverse-order rollback of a staged participant (steps 12/13/14).
    ///
    /// Infallible; the default is a no-op for participants with nothing to unwind.
    /// Called for the failing participant as well as for earlier successful stages.
    fn discard(&self, _context: &StageContext<'_>) {}

    /// Infallible post-commit finalization (step 15a).
    ///
    /// Runs for every participant in registration order regardless of fast-sync
    /// gating; the default is a no-op.
    fn committed(&self, _context: &CommitContext<'_>) {}
}
