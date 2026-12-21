//! Hydration of the runtime ledger caches from persisted storage.
//!
//! Startup does not trust the persistent store: a store can be truncated, half
//! written, or edited between runs. Hydration therefore *reconstructs* the
//! in-memory ledger from the persisted blocks and *proves* that what it read is
//! still a chain before any runtime cache is mutated:
//!
//! 1. read the persisted current-block pointer (height and hash);
//! 2. locate the genesis index — an empty store with an untouched pointer is a
//!    valid no-op, a pointer without genesis is not;
//! 3. walk heights `0..=height`, checking for each one that the indexed hash
//!    exists, the stored block deserializes, the header's own index matches the
//!    height it is stored under, the header hashes to the indexed hash, and the
//!    previous-hash link points at the block read before it;
//! 4. check the tip against the persisted current hash;
//! 5. only then insert every block into [`LedgerContext`] and populate
//!    [`HeaderCache`], and finally record the tip.
//!
//! Because the whole chain is validated before step 5, a corrupt store can never
//! leave a caller with a partially hydrated ledger.
//!
//! Two entry points share this policy:
//!
//! * [`hydrate_ledger`] — full chain hydration for an online node;
//! * [`hydrate_ledger_tip_for_checkpoint_replay`] — tip-only hydration for a
//!   checkpoint-gated offline replay. The caller must authenticate the
//!   checkpoint separately; the persisted tip index, indexed hash, current-hash
//!   pointer and parent linkage are still verified here.
//!
//! The ledger domain owns this logic because every rule it applies is a ledger
//! rule; the node host only chooses the store provider and path.

use crate::ledger::{HeaderCache, LedgerContext};
use crate::ledger_contract::{HashOrIndex, LedgerContract};
use neo_primitives::UInt256;
use neo_storage::persistence::StoreCache;
use std::fmt;
use std::sync::Arc;

/// Result alias for ledger hydration.
pub type LedgerHydrationResult<T> = Result<T, LedgerHydrationError>;

/// Persisted pointer a hydration read was issued for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerField {
    /// Persisted height of the chain tip.
    CurrentIndex,
    /// Persisted hash of the chain tip.
    CurrentHash,
    /// Indexed hash of height 0.
    GenesisIndex,
}

impl fmt::Display for PointerField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PointerField::CurrentIndex => "current block index",
            PointerField::CurrentHash => "current block hash",
            PointerField::GenesisIndex => "genesis block index",
        })
    }
}

/// Why persisted state cannot be hydrated into the runtime ledger.
///
/// Every variant names the persisted fact that failed and the height it failed
/// at, so an operator can tell a corrupt store from an unsupported one. The
/// `Display` strings are also the operator-facing diagnostics: they carry the
/// failing height and both hashes where a link is broken.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LedgerHydrationError {
    /// A persisted pointer read (`current_index`, `current_hash`, ...) failed.
    PointerRead {
        /// Which pointer was being read.
        field: PointerField,
        /// Store-owned failure message.
        message: String,
    },
    /// The current-block pointer exists but no genesis block is indexed.
    PointerWithoutGenesis,
    /// The indexed hash lookup for a height failed.
    HashRead {
        /// Height whose indexed hash was being read.
        index: u32,
        /// Store-owned failure message.
        message: String,
    },
    /// The indexed hash of the persisted tip could not be read.
    TipHashRead {
        /// Tip height whose indexed hash was being read.
        index: u32,
        /// Store-owned failure message.
        message: String,
    },
    /// No block is stored at the height the chain claims.
    MissingBlock {
        /// Height that is missing from storage.
        index: u32,
    },
    /// A stored block could not be deserialized.
    BlockRead {
        /// Height of the block that failed to deserialize.
        index: u32,
        /// Store/codec-owned failure message.
        message: String,
    },
    /// The stored header reports a different height than the one it is indexed under.
    IndexMismatch {
        /// Height the block was stored under.
        index: u32,
        /// Height the stored header reports.
        actual: u32,
    },
    /// The stored header does not hash to the indexed hash.
    HashMismatch {
        /// Height whose hash disagrees.
        index: u32,
        /// Hash stored in the height index.
        indexed: UInt256,
        /// Hash computed from the stored header.
        computed: UInt256,
    },
    /// The previous-hash link to the parent block is broken.
    BrokenLink {
        /// Height whose `prev_hash` disagrees with its parent.
        index: u32,
        /// Hash of the block read immediately before this one.
        expected: UInt256,
        /// `prev_hash` recorded in this block's header.
        actual: UInt256,
    },
    /// The tip does not match the persisted current-hash pointer.
    TipHashMismatch {
        /// Hash stored in the current-block pointer.
        pointer: UInt256,
        /// Hash of the tip the walk ended on.
        tip: UInt256,
    },
    /// Inserting a validated block into the runtime cache failed.
    CacheInsert {
        /// Height whose insertion failed.
        index: u32,
        /// Ledger-owned failure message.
        message: String,
    },
    /// The persisted tip height, indexed hash and current hash disagree.
    InconsistentTip,
    /// The tip's parent is missing from storage.
    MissingTipParent,
    /// The tip's previous-hash link to its parent is broken.
    BrokenTipLink,
}

impl fmt::Display for LedgerHydrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LedgerHydrationError::PointerRead { field, message } => {
                write!(f, "Failed to read {field}: {message}")
            }
            LedgerHydrationError::PointerWithoutGenesis => {
                f.write_str("Current block pointer exists without a genesis block")
            }
            LedgerHydrationError::HashRead { index, message } => {
                write!(f, "Failed to read block hash at height {index}: {message}")
            }
            LedgerHydrationError::TipHashRead { index, message } => {
                write!(f, "Failed to read tip hash at height {index}: {message}")
            }
            LedgerHydrationError::MissingBlock { index } => {
                write!(f, "Block at height {index} not found in storage")
            }
            LedgerHydrationError::BlockRead { index, message } => {
                write!(
                    f,
                    "Failed to deserialize block at height {index}: {message}"
                )
            }
            LedgerHydrationError::IndexMismatch { index, actual } => write!(
                f,
                "Block index mismatch at height {index}: stored header reports {actual}"
            ),
            LedgerHydrationError::HashMismatch {
                index,
                indexed,
                computed,
            } => write!(
                f,
                "Block hash mismatch at height {index}: index contains {indexed}, header hashes to {computed}"
            ),
            LedgerHydrationError::BrokenLink {
                index,
                expected,
                actual,
            } => write!(
                f,
                "Chain integrity broken at height {index}: expected prev_hash {expected}, got {actual}"
            ),
            LedgerHydrationError::TipHashMismatch { pointer, tip } => write!(
                f,
                "Current block hash mismatch: pointer contains {pointer}, tip hashes to {tip}"
            ),
            LedgerHydrationError::CacheInsert { index, message } => {
                write!(f, "Failed to insert hydrated block {index}: {message}")
            }
            LedgerHydrationError::InconsistentTip => {
                f.write_str("Persisted tip height, indexed hash, or current hash is inconsistent")
            }
            LedgerHydrationError::MissingTipParent => {
                f.write_str("Tip parent is missing from storage")
            }
            LedgerHydrationError::BrokenTipLink => {
                f.write_str("Persisted tip parent linkage is inconsistent")
            }
        }
    }
}

impl std::error::Error for LedgerHydrationError {}

/// Key prefix under `STATE_ROOT_STORAGE_ID` (`i32::MIN`) recording the first
/// block height stored in full by a compact `.ncsp` import (`traceable_window_start`).
///
/// Heights in `1..floor` were folded algebraically during bootstrap and only
/// transaction records (plus sparse referenced headers) remain; height `0`
/// (genesis) and `floor..=tip` remain present in `LedgerContract`. Because this
/// key lives under `STATE_ROOT_STORAGE_ID`, it is excluded from MPT `StateRoot`.
pub const PREFIX_TRACEABLE_LEDGER_FLOOR: u8 = 0xf7;

/// Reads the optional compact-sync traceable ledger floor from `store_cache`.
pub fn read_traceable_ledger_floor(store_cache: &StoreCache) -> Option<u32> {
    let key = neo_storage::StorageKey::create(
        crate::stateless::STATE_ROOT_STORAGE_ID,
        PREFIX_TRACEABLE_LEDGER_FLOOR,
    );
    let item = store_cache.get(&key)?;
    let bytes: [u8; 4] = item.value().try_into().ok()?;
    let floor = u32::from_be_bytes(bytes);
    (floor > 1).then_some(floor)
}

/// Reads the persisted current-block pointer.
fn read_pointer(
    ledger_contract: &LedgerContract,
    store_cache: &StoreCache,
) -> LedgerHydrationResult<(u32, UInt256)> {
    let current_height = ledger_contract
        .current_index(store_cache)
        .map_err(|error| LedgerHydrationError::PointerRead {
            field: PointerField::CurrentIndex,
            message: error.to_string(),
        })?;
    let current_hash = ledger_contract.current_hash(store_cache).map_err(|error| {
        LedgerHydrationError::PointerRead {
            field: PointerField::CurrentHash,
            message: error.to_string(),
        }
    })?;
    Ok((current_height, current_hash))
}

/// Returns whether height 0 is indexed, rejecting a pointer without a genesis.
fn has_genesis(
    ledger_contract: &LedgerContract,
    store_cache: &StoreCache,
    current_height: u32,
    current_hash: &UInt256,
) -> LedgerHydrationResult<bool> {
    let first_hash = ledger_contract
        .get_block_hash_by_index(store_cache, 0)
        .map_err(|error| LedgerHydrationError::PointerRead {
            field: PointerField::GenesisIndex,
            message: error.to_string(),
        })?;

    if first_hash.is_some() {
        return Ok(true);
    }
    if current_height != 0 || current_hash != &UInt256::zero() {
        return Err(LedgerHydrationError::PointerWithoutGenesis);
    }
    Ok(false)
}

/// Hydrates the ledger from persisted storage.
///
/// Implements complete storage hydration as per C# Neo `Blockchain.Persist`:
/// loads every persisted block, validates chain integrity, then rebuilds the
/// ledger index and the header cache.
///
/// Reference: C# Neo `Blockchain.cs` initialization logic.
///
/// # Arguments
/// * `store_cache` - The store cache containing persisted data
/// * `ledger` - The ledger to hydrate
/// * `header_cache` - The header cache to populate
///
/// # Errors
/// Returns [`LedgerHydrationError`] if the genesis block is missing while a
/// pointer exists, a block or its indexed hash is missing, a block fails to
/// deserialize, a header disagrees with its height or indexed hash, a
/// previous-hash link is broken, the tip disagrees with the pointer, or the
/// runtime cache refuses a validated block. No runtime cache is mutated when an
/// error is returned.
pub fn hydrate_ledger(
    store_cache: &StoreCache,
    ledger: &Arc<LedgerContext>,
    header_cache: &Arc<HeaderCache>,
) -> LedgerHydrationResult<()> {
    let ledger_contract = LedgerContract::new();
    let (current_height, current_hash) = read_pointer(&ledger_contract, store_cache)?;
    if !has_genesis(&ledger_contract, store_cache, current_height, &current_hash)? {
        return Ok(());
    }

    let mut previous_hash = UInt256::zero();
    let floor = read_traceable_ledger_floor(store_cache);
    let mut index = 0u32;
    while index <= current_height {
        let indexed_hash = ledger_contract
            .get_block_hash_by_index(store_cache, index)
            .map_err(|error| LedgerHydrationError::HashRead {
                index,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingBlock { index })?;
        let block = ledger_contract
            .get_block(store_cache, HashOrIndex::Index(index))
            .map_err(|error| LedgerHydrationError::BlockRead {
                index,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingBlock { index })?;

        if block.index() != index {
            return Err(LedgerHydrationError::IndexMismatch {
                index,
                actual: block.index(),
            });
        }
        let block_hash = block.hash();
        if block_hash != indexed_hash {
            return Err(LedgerHydrationError::HashMismatch {
                index,
                indexed: indexed_hash,
                computed: block_hash,
            });
        }
        if block.prev_hash() != &previous_hash {
            return Err(LedgerHydrationError::BrokenLink {
                index,
                expected: previous_hash,
                actual: *block.prev_hash(),
            });
        }

        previous_hash = block_hash;
        if index == 0
            && let Some(floor_h) = floor
            && floor_h > 1
            && floor_h <= current_height
        {
            let parent_index = floor_h - 1;
            previous_hash = ledger_contract
                .get_block_hash_by_index(store_cache, parent_index)
                .map_err(|error| LedgerHydrationError::HashRead {
                    index: parent_index,
                    message: error.to_string(),
                })?
                .ok_or(LedgerHydrationError::MissingBlock {
                    index: parent_index,
                })?;
            index = floor_h;
            continue;
        }
        if index == u32::MAX {
            break;
        }
        index += 1;
    }

    if current_hash != previous_hash {
        return Err(LedgerHydrationError::TipHashMismatch {
            pointer: current_hash,
            tip: previous_hash,
        });
    }

    // The whole chain is validated in O(1) memory before touching any runtime
    // cache. Populate only the bounded trailing window ending at `current_height`
    // so `header_cache.last()` is always the chain tip without buffering the
    // entire historical chain in RAM.
    let window = u32::try_from(crate::ledger::DEFAULT_BLOCK_CACHE_CAPACITY).unwrap_or(u32::MAX);
    let mut start_index = current_height.saturating_add(1).saturating_sub(window);
    if let Some(floor_h) = floor {
        start_index = start_index.max(floor_h.min(current_height));
    }
    for index in start_index..=current_height {
        let block = ledger_contract
            .get_block(store_cache, HashOrIndex::Index(index))
            .map_err(|error| LedgerHydrationError::BlockRead {
                index,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingBlock { index })?;
        let header = block.header.clone();
        ledger
            .insert_block(block)
            .map_err(|error| LedgerHydrationError::CacheInsert {
                index,
                message: error.to_string(),
            })?;
        header_cache.add(header);
    }
    ledger.record_tip(current_height);

    tracing::info!(
        target: "neo::ledger",
        height = current_height,
        "Storage hydration completed successfully"
    );
    Ok(())
}

/// Hydrates only the bounded trailing window after a clean shutdown.
///
/// Verifies the tip pointer, genesis integrity (when `current_height > 0`), and
/// full continuity/hash linkage of the trailing `DEFAULT_BLOCK_CACHE_CAPACITY`
/// window in O(1) time before touching runtime caches.
pub fn hydrate_ledger_trailing_window(
    store_cache: &StoreCache,
    ledger: &Arc<LedgerContext>,
    header_cache: &Arc<HeaderCache>,
) -> LedgerHydrationResult<()> {
    let ledger_contract = LedgerContract::new();
    let (current_height, current_hash) = read_pointer(&ledger_contract, store_cache)?;
    if !has_genesis(&ledger_contract, store_cache, current_height, &current_hash)? {
        return Ok(());
    }

    if current_height > 0 {
        let genesis_indexed = ledger_contract
            .get_block_hash_by_index(store_cache, 0)
            .map_err(|error| LedgerHydrationError::HashRead {
                index: 0,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingBlock { index: 0 })?;
        let genesis = ledger_contract
            .get_block(store_cache, HashOrIndex::Index(0))
            .map_err(|error| LedgerHydrationError::BlockRead {
                index: 0,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingBlock { index: 0 })?;
        if genesis.index() != 0 {
            return Err(LedgerHydrationError::IndexMismatch {
                index: 0,
                actual: genesis.index(),
            });
        }
        if genesis.prev_hash() != &UInt256::zero() {
            return Err(LedgerHydrationError::BrokenLink {
                index: 0,
                expected: UInt256::zero(),
                actual: *genesis.prev_hash(),
            });
        }
        let genesis_hash = genesis.hash();
        if genesis_hash != genesis_indexed {
            return Err(LedgerHydrationError::HashMismatch {
                index: 0,
                indexed: genesis_indexed,
                computed: genesis_hash,
            });
        }
    }

    let window = u32::try_from(crate::ledger::DEFAULT_BLOCK_CACHE_CAPACITY).unwrap_or(u32::MAX);
    let mut start_index = current_height.saturating_add(1).saturating_sub(window);
    if let Some(floor_h) = read_traceable_ledger_floor(store_cache) {
        start_index = start_index.max(floor_h.min(current_height));
    }
    let mut previous_hash = if start_index == 0 {
        UInt256::zero()
    } else {
        let parent_index = start_index - 1;
        ledger_contract
            .get_block_hash_by_index(store_cache, parent_index)
            .map_err(|error| LedgerHydrationError::HashRead {
                index: parent_index,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingBlock {
                index: parent_index,
            })?
    };

    let count = current_height.saturating_sub(start_index).saturating_add(1) as usize;
    let mut validated = Vec::with_capacity(count);
    for index in start_index..=current_height {
        let indexed_hash = ledger_contract
            .get_block_hash_by_index(store_cache, index)
            .map_err(|error| LedgerHydrationError::HashRead {
                index,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingBlock { index })?;
        let block = ledger_contract
            .get_block(store_cache, HashOrIndex::Index(index))
            .map_err(|error| LedgerHydrationError::BlockRead {
                index,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingBlock { index })?;

        if block.index() != index {
            return Err(LedgerHydrationError::IndexMismatch {
                index,
                actual: block.index(),
            });
        }
        let block_hash = block.hash();
        if block_hash != indexed_hash {
            return Err(LedgerHydrationError::HashMismatch {
                index,
                indexed: indexed_hash,
                computed: block_hash,
            });
        }
        if block.prev_hash() != &previous_hash {
            return Err(LedgerHydrationError::BrokenLink {
                index,
                expected: previous_hash,
                actual: *block.prev_hash(),
            });
        }
        previous_hash = block_hash;
        validated.push(block);
    }

    if current_hash != previous_hash {
        return Err(LedgerHydrationError::TipHashMismatch {
            pointer: current_hash,
            tip: previous_hash,
        });
    }

    for block in validated {
        let index = block.index();
        let header = block.header.clone();
        ledger
            .insert_block(block)
            .map_err(|error| LedgerHydrationError::CacheInsert {
                index,
                message: error.to_string(),
            })?;
        header_cache.add(header);
    }
    ledger.record_tip(current_height);

    tracing::info!(
        target: "neo::ledger",
        height = current_height,
        window_start = start_index,
        window_blocks = count,
        "Trailing-window storage hydration completed successfully"
    );
    Ok(())
}

/// Hydrates only the persisted tip for a checkpoint-gated offline replay.
///
/// This deliberately does not replace full chain hydration for online nodes. The
/// caller must independently authenticate the checkpoint and its audit history
/// before executing successors. The tip index, indexed hash, current-hash pointer,
/// and previous-block linkage are still checked against persistent storage.
///
/// # Errors
/// Returns [`LedgerHydrationError`] on the same conditions as
/// [`hydrate_ledger`], restricted to the tip and its parent.
pub fn hydrate_ledger_tip_for_checkpoint_replay(
    store_cache: &StoreCache,
    ledger: &Arc<LedgerContext>,
    header_cache: &Arc<HeaderCache>,
) -> LedgerHydrationResult<()> {
    let ledger_contract = LedgerContract::new();
    let (current_height, current_hash) = read_pointer(&ledger_contract, store_cache)?;
    if !has_genesis(&ledger_contract, store_cache, current_height, &current_hash)? {
        return Ok(());
    }

    let indexed_hash = ledger_contract
        .get_block_hash_by_index(store_cache, current_height)
        .map_err(|error| LedgerHydrationError::TipHashRead {
            index: current_height,
            message: error.to_string(),
        })?
        .ok_or(LedgerHydrationError::MissingBlock {
            index: current_height,
        })?;
    let tip = ledger_contract
        .get_block(store_cache, HashOrIndex::Index(current_height))
        .map_err(|error| LedgerHydrationError::BlockRead {
            index: current_height,
            message: error.to_string(),
        })?
        .ok_or(LedgerHydrationError::MissingBlock {
            index: current_height,
        })?;
    if tip.index() != current_height || tip.hash() != indexed_hash || indexed_hash != current_hash {
        return Err(LedgerHydrationError::InconsistentTip);
    }
    if current_height > 0 {
        let parent_index = current_height - 1;
        let previous = ledger_contract
            .get_block(store_cache, HashOrIndex::Index(parent_index))
            .map_err(|error| LedgerHydrationError::BlockRead {
                index: parent_index,
                message: error.to_string(),
            })?
            .ok_or(LedgerHydrationError::MissingTipParent)?;
        if previous.index() + 1 != current_height || tip.prev_hash() != &previous.hash() {
            return Err(LedgerHydrationError::BrokenTipLink);
        }
    }

    let tip_hash = tip.hash();
    let header = tip.header.clone();
    ledger
        .insert_block(tip)
        .map_err(|error| LedgerHydrationError::CacheInsert {
            index: current_height,
            message: error.to_string(),
        })?;
    header_cache.add(header);
    ledger.record_tip(current_height);

    tracing::info!(
        target: "neo::ledger",
        height = current_height,
        tip = %tip_hash,
        "Checkpoint tip hydration completed successfully"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::UInt160;
    use neo_protocol::payloads::{Block, Header};
    use neo_protocol::witness::Witness;
    use neo_storage::persistence::StoreCache;
    use neo_storage::persistence::providers::memory_store::MemoryStore;
    use neo_storage::persistence::store::Store;

    fn block(index: u32, previous_hash: UInt256) -> Block {
        Block::from_parts(
            Header::from_parts(
                0,
                previous_hash,
                UInt256::zero(),
                u64::from(index),
                u64::from(index),
                index,
                0,
                UInt160::zero(),
                Witness::new(),
                None,
            ),
            Vec::new(),
        )
    }

    fn chain(length: u32) -> Vec<Block> {
        let mut previous_hash = UInt256::zero();
        (0..length)
            .map(|index| {
                let block = block(index, previous_hash);
                previous_hash = block.hash();
                block
            })
            .collect()
    }

    fn persist_blocks(store_cache: &mut StoreCache, blocks: &[Block]) {
        let ledger_contract = LedgerContract::new();
        for block in blocks {
            ledger_contract
                .store_block_state(store_cache.data_cache(), block, &[])
                .expect("store block through the canonical ledger writer");
        }
        let tip = blocks.last().expect("at least one block");
        ledger_contract
            .set_current_block_state(store_cache.data_cache(), &tip.hash(), tip.index())
            .expect("store current block pointer");
        store_cache.commit();
    }

    fn empty_cache() -> StoreCache {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        StoreCache::new(store)
    }

    #[test]
    fn hydrate_empty_storage_is_noop() {
        let store_cache = empty_cache();
        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());

        hydrate_ledger(&store_cache, &ledger, &header_cache).expect("empty store is valid");
        assert_eq!(ledger.current_height(), 0);
        assert_eq!(header_cache.count(), 0);
    }

    #[test]
    fn hydrate_single_genesis_block() {
        let mut store_cache = empty_cache();
        let blocks = chain(1);
        persist_blocks(&mut store_cache, &blocks);

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        hydrate_ledger(&store_cache, &ledger, &header_cache).expect("hydrate genesis");

        assert_eq!(ledger.current_height(), 0);
        assert_eq!(ledger.block_hash_at(0), Some(blocks[0].hash()));
        assert_eq!(header_cache.count(), 1);
    }

    #[test]
    fn hydrate_complete_chain_indexes_every_height() {
        let mut store_cache = empty_cache();
        let blocks = chain(3);
        persist_blocks(&mut store_cache, &blocks);

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        hydrate_ledger(&store_cache, &ledger, &header_cache).expect("hydrate complete chain");

        assert_eq!(ledger.current_height(), 2);
        for block in &blocks {
            assert_eq!(ledger.block_hash_at(block.index()), Some(block.hash()));
        }
        assert_eq!(header_cache.count(), 3);
    }

    #[test]
    fn checkpoint_replay_hydrates_only_the_authenticated_tip() {
        let mut store_cache = empty_cache();
        let blocks = chain(3);
        persist_blocks(&mut store_cache, &blocks);

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        hydrate_ledger_tip_for_checkpoint_replay(&store_cache, &ledger, &header_cache)
            .expect("hydrate checkpoint tip");

        assert_eq!(ledger.current_height(), 2);
        assert_eq!(ledger.block_hash_at(2), Some(blocks[2].hash()));
        assert_eq!(ledger.block_hash_at(0), None);
        assert_eq!(ledger.block_hash_at(1), None);
        assert_eq!(header_cache.count(), 1);
    }

    #[test]
    fn checkpoint_replay_rejects_broken_tip_parent() {
        let mut store_cache = empty_cache();
        let genesis = block(0, UInt256::zero());
        let broken = block(1, UInt256::from([1u8; 32]));
        persist_blocks(&mut store_cache, &[genesis, broken]);

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        let error = hydrate_ledger_tip_for_checkpoint_replay(&store_cache, &ledger, &header_cache)
            .expect_err("broken tip parent must fail closed");
        assert_eq!(error, LedgerHydrationError::BrokenTipLink);
        assert!(error.to_string().contains("parent linkage"));
        assert_eq!(header_cache.count(), 0);
    }

    #[test]
    fn broken_chain_does_not_partially_hydrate() {
        let mut store_cache = empty_cache();
        let genesis = block(0, UInt256::zero());
        let broken = block(1, UInt256::from([1u8; 32]));
        persist_blocks(&mut store_cache, &[genesis, broken]);

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        let error = hydrate_ledger(&store_cache, &ledger, &header_cache)
            .expect_err("broken previous-hash link must fail closed");

        assert!(matches!(
            error,
            LedgerHydrationError::BrokenLink { index: 1, .. }
        ));
        assert!(error.to_string().contains("Chain integrity broken"));
        assert!(ledger.block_hash_at(0).is_none());
        assert_eq!(header_cache.count(), 0);
    }

    #[test]
    fn hydrate_rejects_missing_block() {
        let mut store_cache = empty_cache();
        let blocks = chain(2);
        let ledger_contract = LedgerContract::new();
        ledger_contract
            .store_block_state(store_cache.data_cache(), &blocks[0], &[])
            .expect("store genesis");
        ledger_contract
            .set_current_block_state(store_cache.data_cache(), &blocks[1].hash(), 1)
            .expect("store tip beyond available blocks");
        store_cache.commit();

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        let error = hydrate_ledger(&store_cache, &ledger, &header_cache)
            .expect_err("missing indexed block must fail closed");

        assert_eq!(error, LedgerHydrationError::MissingBlock { index: 1 });
        assert!(error.to_string().contains("height 1 not found"));
        assert!(ledger.block_hash_at(0).is_none());
        assert_eq!(header_cache.count(), 0);
    }

    #[test]
    fn hydrate_rejects_tip_hash_mismatch() {
        let mut store_cache = empty_cache();
        let blocks = chain(2);
        let ledger_contract = LedgerContract::new();
        for block in &blocks {
            ledger_contract
                .store_block_state(store_cache.data_cache(), block, &[])
                .expect("store block");
        }
        ledger_contract
            .set_current_block_state(store_cache.data_cache(), &blocks[0].hash(), 1)
            .expect("store inconsistent tip");
        store_cache.commit();

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        let error = hydrate_ledger(&store_cache, &ledger, &header_cache)
            .expect_err("tip hash mismatch must fail closed");

        assert!(matches!(
            error,
            LedgerHydrationError::TipHashMismatch { .. }
        ));
        assert!(error.to_string().contains("Current block hash mismatch"));
        assert!(ledger.block_hash_at(0).is_none());
        assert_eq!(header_cache.count(), 0);
    }

    #[test]
    fn pointer_without_genesis_is_rejected() {
        let mut store_cache = empty_cache();
        let ledger_contract = LedgerContract::new();
        ledger_contract
            .set_current_block_state(store_cache.data_cache(), &UInt256::from([2u8; 32]), 4)
            .expect("store pointer without genesis");
        store_cache.commit();

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        let error = hydrate_ledger(&store_cache, &ledger, &header_cache)
            .expect_err("pointer without genesis must fail closed");

        assert_eq!(error, LedgerHydrationError::PointerWithoutGenesis);
        assert_eq!(header_cache.count(), 0);
    }

    #[test]
    fn hydrate_large_chain_leaves_header_cache_headroom() {
        let mut store_cache = empty_cache();
        let total = crate::ledger::DEFAULT_BLOCK_CACHE_CAPACITY + 16;
        let blocks = chain(total as u32);
        persist_blocks(&mut store_cache, &blocks);

        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        hydrate_ledger(&store_cache, &ledger, &header_cache).expect("hydrate large chain");

        assert_eq!(ledger.current_height(), (total - 1) as u32);
        assert_eq!(
            header_cache.count(),
            crate::ledger::DEFAULT_BLOCK_CACHE_CAPACITY
        );
        assert!(!header_cache.full());
        assert_eq!(
            header_cache.last().map(|h| h.index()),
            Some((total - 1) as u32)
        );
    }

    #[test]
    fn trailing_window_hydrates_small_and_large_chains() {
        let mut small_cache = empty_cache();
        let small = chain(5);
        persist_blocks(&mut small_cache, &small);
        let ledger = Arc::new(LedgerContext::default());
        let headers = Arc::new(HeaderCache::new());
        hydrate_ledger_trailing_window(&small_cache, &ledger, &headers).expect("small trailing");
        assert_eq!(ledger.current_height(), 4);
        assert_eq!(headers.count(), 5);

        let mut large_cache = empty_cache();
        let total = crate::ledger::DEFAULT_BLOCK_CACHE_CAPACITY + 24;
        let large = chain(total as u32);
        persist_blocks(&mut large_cache, &large);
        let large_ledger = Arc::new(LedgerContext::default());
        let large_headers = Arc::new(HeaderCache::new());
        hydrate_ledger_trailing_window(&large_cache, &large_ledger, &large_headers)
            .expect("large trailing");
        assert_eq!(large_ledger.current_height(), (total - 1) as u32);
        assert_eq!(
            large_headers.count(),
            crate::ledger::DEFAULT_BLOCK_CACHE_CAPACITY
        );
        assert!(!large_headers.full());
        assert_eq!(large_headers.first_index(), Some(24));
        assert_eq!(
            large_headers.last().map(|h| h.index()),
            Some((total - 1) as u32)
        );
    }

    #[test]
    fn trailing_window_rejects_broken_link_without_partial_mutation() {
        let mut store_cache = empty_cache();
        let genesis = block(0, UInt256::zero());
        let b1 = block(1, genesis.hash());
        let broken = block(2, UInt256::from([9u8; 32]));
        persist_blocks(&mut store_cache, &[genesis, b1, broken]);

        let ledger = Arc::new(LedgerContext::default());
        let headers = Arc::new(HeaderCache::new());
        let err = hydrate_ledger_trailing_window(&store_cache, &ledger, &headers)
            .expect_err("broken trailing link must fail closed");
        assert!(matches!(
            err,
            LedgerHydrationError::BrokenLink { index: 2, .. }
        ));
        assert_eq!(headers.count(), 0);
        assert!(ledger.block_hash_at(0).is_none());
    }
}
