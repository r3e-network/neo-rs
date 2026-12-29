//! Blockchain command types and relay results.

use neo_primitives::{UInt256, VerifyResult};
use neo_protocol::payloads::Block;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

// Re-export RelayResult from primitives and shared event structs from protocol.
pub use neo_primitives::RelayResult;
pub use neo_protocol::chain_events::{PersistCompleted, PersistFailed, RelayOutcome};

/// Typed reply sink for inventory/transaction relay outcomes.
///
/// Replaces untyped `Option<ActorRef>` reply senders: long-lived peers hold a
/// reusable bounded `mpsc::Sender`, while one-shot RPC callers use a `oneshot`.
#[derive(Debug)]
pub enum RelayReply {
    /// Reusable bounded channel owned by a `RemoteNode` session loop.
    Channel(mpsc::Sender<RelayOutcome>),
    /// Single-use channel owned by a synchronous/async RPC caller.
    Oneshot(oneshot::Sender<RelayOutcome>),
}

impl RelayReply {
    /// Delivers `outcome` without blocking the blockchain event loop.
    pub fn deliver(self, outcome: RelayOutcome) {
        match self {
            Self::Channel(tx) => {
                let _ = tx.try_send(outcome);
            }
            Self::Oneshot(tx) => {
                let _ = tx.send(outcome);
            }
        }
    }
}

/// Result of classifying an incoming block relative to current height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportDisposition {
    /// Block already seen (height <= current).
    AlreadySeen,
    /// Block is the next expected (height == current + 1).
    NextExpected,
    /// Block is from the future (height > current + 1).
    FutureGap,
}

/// Classifies an incoming block based on its index relative to current blockchain height.
pub fn classify_import_block(current_height: u32, block_index: u32) -> ImportDisposition {
    if block_index <= current_height {
        ImportDisposition::AlreadySeen
    } else if block_index == current_height.saturating_add(1) {
        ImportDisposition::NextExpected
    } else {
        ImportDisposition::FutureGap
    }
}

/// List of unverified blocks pending import.
pub type UnverifiedBlocksList = Vec<Arc<Block>>;

/// One-shot callback invoked when `Blockchain::handle_headers` finishes updating `header_cache`.
pub struct HeadersDone(Option<Box<dyn FnOnce() + Send>>);

impl HeadersDone {
    /// Wraps `callback` so it fires once on [`Self::finish`] or drop.
    pub fn new(callback: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(callback)))
    }

    /// Runs the callback immediately if it has not fired yet.
    pub fn finish(mut self) {
        if let Some(cb) = self.0.take() {
            cb();
        }
    }
}

impl Drop for HeadersDone {
    fn drop(&mut self) {
        if let Some(cb) = self.0.take() {
            cb();
        }
    }
}

impl std::fmt::Debug for HeadersDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("HeadersDone")
            .field(&self.0.is_some())
            .finish()
    }
}

/// Blockchain command sent to the blockchain loop.
#[derive(Debug)]
pub enum BlockchainCommand {
    /// Import a block.
    Import(Import),
    /// Fill the memory pool.
    FillMemoryPool(FillMemoryPool),
    /// Reverify an inventory item.
    Reverify(Reverify),
    /// Initialize the blockchain.
    Initialize,
    /// Preverify completed event.
    PreverifyCompleted {
        /// Verification outcome and transaction payload.
        completed: PreverifyCompleted,
        /// Optional reply sink for the submitter (peer or RPC caller).
        reply: Option<RelayReply>,
    },
    /// Inventory block command.
    InventoryBlock {
        /// Block received from network inventory.
        block: Arc<Block>,
        /// Whether to relay the block after successful verification.
        relay: bool,
        /// Optional peer identifier for per-height unverified block deduplication.
        sender_id: Option<u64>,
        /// Optional reply sink for the submitter (peer or RPC caller).
        reply: Option<RelayReply>,
    },
    /// Inventory extensible command.
    InventoryExtensible {
        /// Extensible payload received from network inventory.
        payload: neo_protocol::payloads::Extensible,
        /// Whether to relay the payload after successful verification.
        relay: bool,
        /// Optional reply sink for the submitter (peer or RPC caller).
        reply: Option<RelayReply>,
    },
    /// Headers command.
    Headers {
        /// Header-only block wrappers received from a peer.
        headers: Vec<Arc<Block>>,
        /// Optional completion callback fired strictly after `header_cache` updates.
        on_done: Option<HeadersDone>,
    },
    /// Drain unverified blocks.
    DrainUnverified,
    /// Idle reverify command.
    Idle,
    /// Persist completed event.
    PersistCompleted(PersistCompleted),
}

/// Import block command.
#[derive(Debug)]
pub struct Import {
    /// Leading block of the import batch.
    pub block: Arc<Block>,
    /// Ordered blocks included in the import request.
    pub blocks: Vec<Arc<Block>>,
    /// Whether blocks must pass verification before persistence.
    pub verify: bool,
    /// Optional reply sink notified when the import finishes.
    pub reply: Option<oneshot::Sender<ImportResult>>,
}

/// Typed outcome of an import request.
///
/// `block` is the highest block that is *durably committed* locally — it is
/// never advanced before the store commit succeeds. `error` describes why the
/// import stopped when it did not consume every requested block.
#[derive(Debug, Clone)]
pub struct ImportResult {
    /// Highest block confirmed committed by the persistence pipeline.
    ///
    /// `None` when the request committed nothing (no system context, an
    /// out-of-sequence first block, or every block already present).
    pub block: Option<Arc<Block>>,
    /// The failure that stopped the import, if any.
    pub error: Option<ImportError>,
}

impl ImportResult {
    /// Builds a successful outcome for the last committed block.
    pub fn succeeded(block: Arc<Block>) -> Self {
        Self {
            block: Some(block),
            error: None,
        }
    }

    /// Builds a failed outcome for the last committed block, if any.
    pub fn failed(block: Option<Arc<Block>>, error: ImportError) -> Self {
        Self {
            block,
            error: Some(error),
        }
    }

    /// Returns `true` when every requested block was committed.
    pub fn is_success(&self) -> bool {
        self.error.is_none()
    }

    /// Returns the last durably committed block, if the request committed one.
    pub fn committed_block(&self) -> Option<&Arc<Block>> {
        self.block.as_ref()
    }
}

/// Reason an import request stopped before consuming all of its blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImportError {
    /// No system context was attached, so nothing could be persisted.
    SystemUnavailable,
    /// The block failed verification against the local chain state.
    VerificationFailure {
        /// Height of the block that failed verification.
        index: u32,
    },
    /// A local storage/pipeline failure prevented the durable commit.
    PersistenceFailure {
        /// Height of the block that failed to persist.
        index: u32,
    },
    /// The block is ahead of the next expected height.
    FutureGap {
        /// Height of the out-of-sequence block.
        index: u32,
        /// Next block height expected by the local chain.
        expected: u32,
    },
    /// Every requested block was already committed before the request.
    AlreadyComplete,
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::SystemUnavailable => {
                f.write_str("import requested before the system context was attached")
            }
            ImportError::VerificationFailure { index } => {
                write!(f, "block {index} failed verification during import")
            }
            ImportError::PersistenceFailure { index } => {
                write!(f, "block {index} could not be committed by local storage")
            }
            ImportError::FutureGap { index, expected } => write!(
                f,
                "import block out of sequence: expected {expected}, received {index}"
            ),
            ImportError::AlreadyComplete => {
                f.write_str("every requested import block was already committed")
            }
        }
    }
}

/// Fill memory pool command.
#[derive(Debug)]
pub struct FillMemoryPool {
    /// Transactions queued to populate the memory pool.
    pub transactions: Vec<neo_protocol::payloads::Transaction>,
    /// Optional reply sink notified when filling completes.
    pub reply: Option<oneshot::Sender<FillCompleted>>,
}

/// Fill completed event.
#[derive(Debug, Clone)]
pub struct FillCompleted;

/// Reverify inventory command.
#[derive(Debug, Clone)]
pub struct Reverify {
    /// Inventory items scheduled for reverification.
    pub items: Vec<ReverifyItem>,
    /// Additional inventory items scheduled for reverification.
    pub inventories: Vec<ReverifyItem>,
}

/// Item to reverify.
#[derive(Debug, Clone)]
pub struct ReverifyItem {
    /// Inventory hash.
    pub hash: UInt256,
    /// Inventory payload to reverify.
    pub payload: InventoryPayload,
}

/// Event emitted when state-independent transaction verification completes.
///
/// Canonical definition: `neo-mempool`'s router produces this event and the
/// blockchain actor consumes it. Both sides share this type, so there is no
/// mirrored struct and no field-by-field conversion at the crate boundary.
#[derive(Debug, Clone)]
pub struct PreverifyCompleted {
    /// Hash of the verified transaction.
    pub hash: UInt256,
    /// Outcome of the state-independent verification.
    pub result: VerifyResult,
    /// The transaction that was verified.
    pub transaction: neo_protocol::payloads::Transaction,
    /// Whether the transaction should be relayed after verification.
    pub relay: bool,
    /// Pre-classified standard witness outcomes when state-independent verification succeeded.
    pub classified_witnesses: Option<crate::ledger::ClassifiedWitnesses>,
    /// Snapshot height when a state-dependent precheck produced `result` (`None` otherwise).
    pub precheck_height: Option<u32>,
}

/// Typed handle for sending [`BlockchainCommand`] values to the blockchain loop.
#[derive(Clone, Debug)]
pub struct BlockchainHandle {
    tx: mpsc::Sender<BlockchainCommand>,
}

impl BlockchainHandle {
    /// Creates a new blockchain handle wrapping a bounded command channel.
    pub fn new(tx: mpsc::Sender<BlockchainCommand>) -> Self {
        Self { tx }
    }

    /// Returns a reference to the underlying channel sender.
    pub fn sender(&self) -> &mpsc::Sender<BlockchainCommand> {
        &self.tx
    }

    /// Returns `true` when the blockchain loop has shut down.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Enqueues a command without waiting for mailbox capacity.
    pub fn try_send(&self, cmd: BlockchainCommand) -> Result<(), String> {
        self.tx.try_send(cmd).map_err(|e| e.to_string())
    }

    /// Enqueues a command asynchronously with backpressure.
    pub async fn send(&self, cmd: BlockchainCommand) -> Result<(), String> {
        self.tx.send(cmd).await.map_err(|e| e.to_string())
    }
}

/// Inventory payload wrapper.
#[derive(Debug, Clone)]
pub enum InventoryPayload {
    /// Full block payload.
    Block(Arc<Block>),
    /// Transaction payload.
    Transaction(neo_protocol::payloads::Transaction),
    /// Extensible payload.
    Extensible(neo_protocol::payloads::Extensible),
    /// Raw inventory type and serialized payload bytes.
    Raw(neo_primitives::InventoryType, Vec<u8>),
}
