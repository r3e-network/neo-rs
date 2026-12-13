//! Blockchain command types and relay results.

use neo_actors::ActorRef;
use neo_primitives::{UInt256, VerifyResult};
use neo_protocol::execution::Block;
use std::sync::Arc;

// Re-export RelayResult from primitives
pub use neo_primitives::RelayResult;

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

/// Event emitted after a block has been persisted successfully.
#[derive(Debug, Clone)]
pub struct PersistCompleted {
    /// Block that was committed.
    pub block: Arc<Block>,
}

/// Event emitted when block persistence fails.
#[derive(Debug, Clone)]
pub struct PersistFailed {
    /// Block whose persistence failed.
    pub block: Arc<Block>,
    /// Error message describing the persistence failure.
    pub error: String,
}

/// Blockchain command sent to the blockchain actor.
#[derive(Debug, Clone)]
pub enum BlockchainCommand {
    /// Import a block.
    Import(Import),
    /// Fill the memory pool.
    FillMemoryPool(FillMemoryPool),
    /// Reverify an inventory item.
    Reverify(Reverify),
    /// Initialize the blockchain
    Initialize,
    /// Preverify completed event
    PreverifyCompleted(PreverifyCompleted),
    /// Inventory block command.
    ///
    /// Every inbound block is verified by the actor: the former `pre_verified`
    /// flag had no producer that ever set it to `true`, so accepting it only
    /// offered a way to skip state-dependent validation.
    InventoryBlock {
        /// Block received from network inventory.
        block: Arc<Block>,
        /// Whether to relay the block after successful verification.
        relay: bool,
    },
    /// Inventory extensible command
    InventoryExtensible {
        /// Extensible payload received from network inventory.
        payload: neo_protocol::payloads::Extensible,
        /// Whether to relay the payload after successful verification.
        relay: bool,
    },
    /// Headers command
    Headers(Vec<Arc<Block>>),
    /// Drain unverified blocks
    DrainUnverified,
    /// Idle reverify command
    Idle,
    /// Persist completed event
    PersistCompleted(PersistCompleted),
    /// Fill completed event
    FillCompleted(FillCompleted),
    /// Relay result
    RelayResult(RelayResult<()>),
}

/// Import block command.
#[derive(Debug, Clone)]
pub struct Import {
    /// Leading block of the import batch.
    pub block: Arc<Block>,
    /// Ordered blocks included in the import request.
    pub blocks: Vec<Arc<Block>>,
    /// Whether blocks must pass verification before persistence.
    pub verify: bool,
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
#[derive(Debug, Clone)]
pub struct FillMemoryPool {
    /// Transactions queued to populate the memory pool.
    pub transactions: Vec<neo_protocol::payloads::Transaction>,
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
}

/// Blockchain actor handle wrapping an ActorRef.
///
/// Provides type-safe messaging to the blockchain actor with proper error
/// handling for mailbox capacity and actor lifecycle. All messaging methods
/// delegate to the underlying ActorRef, converting actor runtime errors to
/// String-based errors for consistency with the ledger layer API.
///
/// # Error Handling
///
/// All messaging methods return `Result<(), String>`:
/// - `Ok(())` - Message successfully enqueued to the actor's mailbox
/// - `Err(msg)` - Mailbox full, actor stopped, or system shutdown
///
/// Callers should handle mailbox-full errors by either:
/// 1. Using `tell_from_async` to apply backpressure
/// 2. Dropping the message if it's non-critical
/// 3. Logging and continuing with degraded functionality
///
/// # Implementation Note
///
/// This is the authoritative BlockchainHandle implementation for neo-ledger.
/// Higher layers (such as neo-system) may re-export or wrap this type, but
/// they should delegate to this implementation rather than reimplementing
/// the actor messaging logic.
///
/// # Reference
///
/// See C# Neo: `NeoSystem.Blockchain` (property returning the blockchain actor reference)
#[derive(Clone, Debug)]
pub struct BlockchainHandle {
    actor_ref: ActorRef,
}

impl BlockchainHandle {
    /// Creates a new blockchain handle wrapping the given actor reference.
    ///
    /// # Arguments
    ///
    /// * `actor_ref` - Reference to the blockchain actor spawned by the actor system
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { actor_ref }
    }

    /// Returns a reference to the underlying actor reference.
    ///
    /// Useful for advanced operations like watching the actor for termination.
    pub fn raw_ref(&self) -> &ActorRef {
        &self.actor_ref
    }

    /// Sends a message to the blockchain actor without specifying a sender.
    ///
    /// Uses non-blocking `try_send` - if the mailbox is full, returns an error
    /// immediately rather than waiting.
    ///
    /// # Type Parameters
    ///
    /// * `M` - Message type, must be `Any + Send + 'static` for actor messaging
    ///
    /// # Errors
    ///
    /// Returns `Err` if:
    /// - The actor's mailbox is full (bounded capacity exceeded)
    /// - The actor has stopped
    /// - The actor system is shutting down
    ///
    /// # Example
    ///
    /// ```ignore
    /// handle.tell(BlockchainCommand::Initialize)?;
    /// handle.tell(BlockchainCommand::Import(import_cmd))?;
    /// ```
    pub fn tell<M>(&self, msg: M) -> Result<(), String>
    where
        M: std::any::Any + Send + 'static,
    {
        self.actor_ref.tell(msg).map_err(|e| e.to_string())
    }

    /// Sends a message to the blockchain actor with an explicit sender.
    ///
    /// Uses non-blocking `try_send` - if the mailbox is full, returns an error
    /// immediately. The optional actor reference is preserved in the envelope
    /// so request/reply handlers can return their terminal result to the caller.
    ///
    /// # Type Parameters
    ///
    /// * `M` - Message type, must be `Any + Send + 'static`
    ///
    /// # Arguments
    ///
    /// * `msg` - The message to send
    /// * `sender` - Optional actor reference receiving the reply
    ///
    /// # Errors
    ///
    /// Returns `Err` if:
    /// - The actor's mailbox is full
    /// - The actor has stopped
    /// - The actor system is shutting down
    pub fn tell_from<M>(&self, msg: M, sender: Option<ActorRef>) -> Result<(), String>
    where
        M: std::any::Any + Send + 'static,
    {
        self.actor_ref
            .tell_from(msg, sender)
            .map_err(|e| e.to_string())
    }

    /// Sends a message to the blockchain actor from an async context.
    ///
    /// Uses backpressured `send` - if the mailbox is full, this will await
    /// capacity rather than returning an error immediately. This is useful
    /// for critical messages that should not be dropped.
    ///
    /// # Type Parameters
    ///
    /// * `M` - Message type, must be `Any + Send + 'static`
    ///
    /// # Arguments
    ///
    /// * `msg` - The message to send
    /// * `sender` - Optional actor reference receiving the reply
    ///
    /// # Errors
    ///
    /// Returns `Err` if:
    /// - The actor has stopped
    /// - The actor system is shutting down
    ///
    /// # Note
    ///
    /// Unlike `tell` and `tell_from`, this method will NOT fail if the mailbox
    /// is temporarily full - it will wait for capacity. However, it will still
    /// fail if the actor or system is permanently stopped.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Critical persist operation - wait for mailbox capacity
    /// handle.tell_from_async(
    ///     BlockchainCommand::PersistCompleted(event),
    ///     Some(actor_context.self_ref())
    /// ).await?;
    /// ```
    pub async fn tell_from_async<M>(&self, msg: M, sender: Option<ActorRef>) -> Result<(), String>
    where
        M: std::any::Any + Send + 'static,
    {
        self.actor_ref
            .tell_from_async(msg, sender)
            .await
            .map_err(|e| e.to_string())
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
