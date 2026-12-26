//! Shared in-memory ledger cache mirroring the behaviour of the C# `NeoSystem`.
//!
//! Distributed from `neo-core::ledger::ledger_context`. Uses `neo-protocol`
//! payload types and `neo-codec` result types instead of the former neo-core
//! internal types.
//!
//! # Bounded retention
//!
//! A node must never keep every block, header and extensible payload it has ever
//! seen in memory: the chain is unbounded and any peer can propose any height.
//! Every collection in this struct is therefore bounded.
//!
//! * Block hashes and headers live in a height window of
//!   [`DEFAULT_BLOCK_CACHE_CAPACITY`] entries (configurable through
//!   [`LedgerContext::with_capacities`]). The oldest heights are evicted first,
//!   and a jump to a height beyond the retained window is refused instead of
//!   being allocated: a single block claiming a far-future height can neither
//!   grow the index vector to that height nor evict the legitimate window.
//! * Block bodies form an insertion-ordered FIFO of the same capacity. They are
//!   also charged to a [`BlockCacheBudget`] shared with the blockchain actor's
//!   block caches (see [`crate::ledger::block_cache_budget`]): a body is cached only
//!   while its bytes fit, the oldest bodies make room for a newer one, and a
//!   body that cannot fit is not cached at all.
//! * Extensible payloads are an LRU of [`DEFAULT_EXTENSIBLE_CACHE_CAPACITY`]
//!   entries.
//! * The transaction cache is bounded by the memory pool that feeds it.
//!
//! Evicted heights remain available through the persistent store; these caches
//! are a fast path for recently seen data, never the source of truth.
//!
//! # Lock Ordering
//!
//! When acquiring multiple locks in this struct, follow this order to prevent deadlocks:
//! 1. `hashes_by_index`
//! 2. `headers_by_index`
//! 3. `blocks_by_hash`
//! 4. `extensibles_by_hash`
//! 5. `transactions_by_hash`
//!
//! See `docs/LOCK_ORDERING.md` for the global lock hierarchy.

use crate::ledger::block_cache_budget::{
    BlockCacheBudget, BlockCacheReservation, payload_block_cache_cost,
};
use lru::LruCache;
use neo_primitives::UInt256;
use neo_primitives::codec::IoResult;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::extensible::Extensible;
use neo_protocol::payloads::header::Header;
use neo_protocol::payloads::transaction::Transaction;
use parking_lot::RwLock;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Default number of block bodies and headers retained in memory.
///
/// Sized for the fast-sync window: enough to answer peer requests for recent
/// data without pinning the entire chain.
pub const DEFAULT_BLOCK_CACHE_CAPACITY: usize = 2048;

/// Default number of extensible payloads retained in memory.
pub const DEFAULT_EXTENSIBLE_CACHE_CAPACITY: usize = 1024;

/// Outcome of writing one height into a [`HeightWindow`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowInsert {
    /// The height was stored inside the retained window.
    Indexed,
    /// The height predates the retained window (already evicted); not indexed.
    Stale,
    /// The height is too far ahead of the retained window; the jump was refused
    /// instead of being allocated.
    TooFarAhead,
}

/// Bounded, height-indexed window of ledger entries.
///
/// `entries[0]` corresponds to absolute height `base`. The window holds at most
/// `capacity` heights, so its memory is constant no matter how high the chain
/// grows or what height a peer claims.
struct HeightWindow<T> {
    /// Absolute height of `entries[0]`.
    base: u32,
    entries: VecDeque<T>,
    capacity: usize,
    /// Value used to fill heights that were skipped inside the window.
    empty: T,
}

impl<T: Clone> HeightWindow<T> {
    fn new(capacity: usize, empty: T) -> Self {
        Self {
            base: 0,
            entries: VecDeque::new(),
            capacity: capacity.max(1),
            empty,
        }
    }

    /// Highest height currently addressable by the window, when any.
    fn newest(&self) -> Option<u32> {
        if self.entries.is_empty() {
            return None;
        }
        let len = u32::try_from(self.entries.len()).ok()?;
        Some(self.base.saturating_add(len - 1))
    }

    /// Returns the entry at `index`, if that height is still retained.
    fn get(&self, index: u32) -> Option<&T> {
        let offset = usize::try_from(index.checked_sub(self.base)?).ok()?;
        self.entries.get(offset)
    }

    /// Returns the vector offset of `index`, if that height is retained.
    fn offset_of(&self, index: u32) -> Option<usize> {
        let offset = usize::try_from(index.checked_sub(self.base)?).ok()?;
        (offset < self.entries.len()).then_some(offset)
    }

    /// Stores `value` at `index`, evicting the oldest heights as needed.
    fn insert(&mut self, index: u32, value: T) -> WindowInsert {
        // A height below the window base was evicted when the window slid.
        if index < self.base {
            return WindowInsert::Stale;
        }

        // Refuse a jump larger than the whole window: one block claiming a
        // far-future height must not evict every legitimate retained entry, and
        // the gap must never be allocated. Block *bodies* stay reachable by hash;
        // only the height index is refused.
        if let Some(newest) = self.newest()
            && index > newest
            && index - newest > self.capacity_span()
        {
            return WindowInsert::TooFarAhead;
        }

        // Keep `index` inside `[base, base + capacity)`. Anything below the new
        // base is the oldest retained height and is dropped first.
        let lowest_kept = index.saturating_sub(self.capacity_span());
        if lowest_kept > self.base {
            let drop_count = usize::try_from(lowest_kept - self.base).unwrap_or(usize::MAX);
            let dropped = drop_count.min(self.entries.len());
            self.entries.drain(..dropped);
            self.base = self.base.saturating_add(dropped as u32);
        }

        let offset = usize::try_from(index - self.base).unwrap_or(usize::MAX);
        if offset >= self.capacity {
            // The jump consumed the entire window: re-anchor on the new height
            // rather than allocating the gap.
            self.entries.clear();
            self.base = index;
            self.entries.push_back(value);
            return WindowInsert::Indexed;
        }

        while self.entries.len() <= offset {
            self.entries.push_back(self.empty.clone());
        }
        self.entries[offset] = value;
        WindowInsert::Indexed
    }

    /// Number of heights the window can address, minus one (the span).
    fn capacity_span(&self) -> u32 {
        u32::try_from(self.capacity.saturating_sub(1)).unwrap_or(u32::MAX)
    }

    /// Clears the window and re-anchors `entries[0]` at `index` with `value`.
    fn reanchor(&mut self, index: u32, value: T) {
        self.entries.clear();
        self.base = index;
        self.entries.push_back(value);
    }
}

/// A cached block body together with the budget bytes it pays for.
struct CachedBody {
    // Declared before the reservation so the body is freed before its bytes
    // are returned to the budget.
    block: Block,
    reservation: BlockCacheReservation,
}

#[derive(Clone, Copy, Default)]
struct FastUInt256HashBuilder;

#[derive(Default)]
struct FastUInt256Hasher(u64);

impl Hasher for FastUInt256Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.write_u64(u64::from_le_bytes(chunk));
        }
        for &byte in remainder {
            self.0 = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(byte);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ i;
    }
}

impl BuildHasher for FastUInt256HashBuilder {
    type Hasher = FastUInt256Hasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastUInt256Hasher::default()
    }
}

/// Insertion-ordered block body cache, bounded by entry count and by the
/// shared block cache budget.
struct BlockBodyCache {
    blocks: HashMap<UInt256, CachedBody, FastUInt256HashBuilder>,
    order: VecDeque<UInt256>,
    capacity: usize,
    budget: Arc<BlockCacheBudget>,
    /// Sum of the reservations held by `blocks`.
    retained_bytes: usize,
}

impl BlockBodyCache {
    fn new(capacity: usize, budget: Arc<BlockCacheBudget>) -> Self {
        Self {
            blocks: HashMap::with_hasher(FastUInt256HashBuilder),
            order: VecDeque::new(),
            capacity: capacity.max(1),
            budget,
            retained_bytes: 0,
        }
    }

    /// Caches `block`, evicting the oldest bodies of this cache as needed.
    ///
    /// Returns false when the body was not cached because the budget cannot
    /// hold it even with every other body of this cache evicted. Bytes held by
    /// other caches are never reclaimed from here.
    fn insert(&mut self, hash: UInt256, block: Block) -> bool {
        let cost = payload_block_cache_cost(&block);
        // A body cached again under the same hash keeps its place in the
        // eviction order; its old bytes are returned first so it is charged
        // once.
        let existed = self.remove_body(&hash);

        let reservation = if cost > self.retained_bytes.saturating_add(self.budget.available()) {
            // Evicting this cache empty would still not make room.
            None
        } else {
            loop {
                if let Some(reservation) = self.budget.try_reserve(cost) {
                    break Some(reservation);
                }
                if !self.evict_oldest_except(&hash) {
                    break None;
                }
            }
        };

        let Some(reservation) = reservation else {
            if existed {
                self.order.retain(|cached| cached != &hash);
            }
            return false;
        };

        self.retained_bytes = self.retained_bytes.saturating_add(reservation.bytes());
        self.blocks.insert(hash, CachedBody { block, reservation });
        if !existed {
            self.order.push_back(hash);
        }
        // Never evict the entry that was just inserted.
        while self.order.len() > self.capacity {
            if !self.evict_oldest_except(&hash) {
                break;
            }
        }
        true
    }

    /// Drops the body cached under `hash`, leaving its eviction-order slot.
    fn remove_body(&mut self, hash: &UInt256) -> bool {
        let Some(cached) = self.blocks.remove(hash) else {
            return false;
        };
        self.retained_bytes = self
            .retained_bytes
            .saturating_sub(cached.reservation.bytes());
        true
    }

    /// Evicts the oldest body other than `keep`. Returns false when there is
    /// none.
    fn evict_oldest_except(&mut self, keep: &UInt256) -> bool {
        let oldest = if self.order.front().is_some_and(|cached| cached != keep) {
            self.order.pop_front()
        } else {
            let Some(position) = self.order.iter().position(|cached| cached != keep) else {
                return false;
            };
            self.order.remove(position)
        };
        let Some(oldest) = oldest else {
            return false;
        };
        self.remove_body(&oldest);
        true
    }

    /// Evicts the oldest bodies until `bytes_needed` bytes were returned to
    /// the budget or the cache is empty. Returns the bytes returned.
    fn evict_bytes(&mut self, bytes_needed: usize) -> usize {
        let before = self.retained_bytes;
        while before.saturating_sub(self.retained_bytes) < bytes_needed {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.remove_body(&oldest);
        }
        before.saturating_sub(self.retained_bytes)
    }

    fn get(&self, hash: &UInt256) -> Option<&Block> {
        self.blocks.get(hash).map(|cached| &cached.block)
    }

    fn len(&self) -> usize {
        self.blocks.len()
    }
}

/// Centralised cache that tracks recently seen ledger data (blocks, headers,
/// transactions, extensible payloads) for fast access by networking
/// components. Matches the responsibilities of the C# `LedgerContext`, with
/// bounded retention (see the module documentation).
///
/// # Thread Safety
///
/// All fields are protected by `RwLock` or atomic operations. Multiple readers
/// can access simultaneously, but writers have exclusive access.
///
/// # Lock Ordering
///
/// The locks in this structure must be acquired in the order defined at the module level.
/// Most methods only acquire a single lock, which is always safe.
pub struct LedgerContext {
    best_height: AtomicU32,
    best_header: AtomicU32,
    hashes_by_index: RwLock<HeightWindow<UInt256>>,
    headers_by_index: RwLock<HeightWindow<Option<Header>>>,
    blocks_by_hash: RwLock<BlockBodyCache>,
    extensibles_by_hash: RwLock<LruCache<UInt256, Extensible>>,
    transactions_by_hash: RwLock<LruCache<UInt256, Transaction>>,
    block_capacity: usize,
    extensible_capacity: usize,
    block_cache_budget: Arc<BlockCacheBudget>,
}

impl std::fmt::Debug for LedgerContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerContext")
            .field("best_height", &self.best_height.load(Ordering::Relaxed))
            .field("best_header", &self.best_header.load(Ordering::Relaxed))
            .field("block_capacity", &self.block_capacity)
            .field("extensible_capacity", &self.extensible_capacity)
            .field("block_cache_budget", &self.block_cache_budget)
            .finish_non_exhaustive()
    }
}

impl Default for LedgerContext {
    fn default() -> Self {
        Self::new()
    }
}

impl LedgerContext {
    /// Creates a context with the default bounded capacities.
    pub fn new() -> Self {
        Self::with_capacities(
            DEFAULT_BLOCK_CACHE_CAPACITY,
            DEFAULT_EXTENSIBLE_CACHE_CAPACITY,
        )
    }

    /// Creates a context retaining at most `block_capacity` blocks/headers and
    /// `extensible_capacity` extensible payloads.
    ///
    /// A zero capacity is raised to one so the caches stay usable.
    pub fn with_capacities(block_capacity: usize, extensible_capacity: usize) -> Self {
        Self::with_capacities_and_budget(
            block_capacity,
            extensible_capacity,
            BlockCacheBudget::with_default_limit(),
        )
    }

    /// Like [`Self::with_capacities`], charging cached block bodies to
    /// `block_cache_budget` instead of a budget of the default size.
    pub fn with_capacities_and_budget(
        block_capacity: usize,
        extensible_capacity: usize,
        block_cache_budget: Arc<BlockCacheBudget>,
    ) -> Self {
        let block_capacity = block_capacity.max(1);
        let extensible_capacity = NonZeroUsize::new(extensible_capacity.max(1))
            .expect("extensible cache capacity is non-zero");
        Self {
            best_height: AtomicU32::new(0),
            best_header: AtomicU32::new(0),
            hashes_by_index: RwLock::new(HeightWindow::new(block_capacity, UInt256::zero())),
            headers_by_index: RwLock::new(HeightWindow::<Option<Header>>::new(
                block_capacity,
                None,
            )),
            blocks_by_hash: RwLock::new(BlockBodyCache::new(
                block_capacity,
                Arc::clone(&block_cache_budget),
            )),
            extensibles_by_hash: RwLock::new(LruCache::new(extensible_capacity)),
            transactions_by_hash: RwLock::new(LruCache::new(
                NonZeroUsize::new(16_384).expect("tx cache capacity is non-zero"),
            )),
            block_capacity,
            extensible_capacity: extensible_capacity.get(),
            block_cache_budget,
        }
    }

    /// Byte budget the cached block bodies are charged to.
    ///
    /// The blockchain actor charges its own block caches to the same budget,
    /// so the bytes all of them retain stay within one limit.
    pub fn block_cache_budget(&self) -> Arc<BlockCacheBudget> {
        Arc::clone(&self.block_cache_budget)
    }

    /// Number of block bodies / headers this context retains.
    pub fn block_capacity(&self) -> usize {
        self.block_capacity
    }

    /// Number of extensible payloads this context retains.
    pub fn extensible_capacity(&self) -> usize {
        self.extensible_capacity
    }

    /// Number of block bodies currently cached.
    pub fn cached_block_count(&self) -> usize {
        self.blocks_by_hash.read().len()
    }

    /// Budget bytes currently held by the cached block bodies.
    pub fn cached_block_bytes(&self) -> usize {
        self.blocks_by_hash.read().retained_bytes
    }

    /// Evicts the oldest cached block bodies until at least `bytes_needed`
    /// bytes were returned to the block cache budget, or none are left.
    /// Returns the number of bytes returned.
    ///
    /// Bodies cached here are a fast path only (see the module
    /// documentation), so the blockchain actor reclaims them before it gives
    /// up any block that is still waiting to be persisted.
    pub fn evict_block_bodies(&self, bytes_needed: usize) -> usize {
        self.blocks_by_hash.write().evict_bytes(bytes_needed)
    }

    /// Returns the highest block index recorded in memory.
    pub fn current_height(&self) -> u32 {
        self.best_height.load(Ordering::Relaxed)
    }

    /// Updates in-memory tip trackers without storing block/header bodies.
    pub fn record_tip(&self, index: u32) {
        self.best_height.fetch_max(index, Ordering::Relaxed);
        self.best_header.fetch_max(index, Ordering::Relaxed);
    }

    /// Inserts a transaction into the mempool cache and returns its hash.
    pub fn insert_transaction(&self, transaction: Transaction) -> IoResult<UInt256> {
        let hash = transaction.try_hash()?;
        self.transactions_by_hash.write().put(hash, transaction);
        Ok(hash)
    }

    /// Removes a transaction from the mempool cache if present.
    pub fn remove_transaction(&self, hash: &UInt256) -> Option<Transaction> {
        self.transactions_by_hash.write().pop(hash)
    }

    /// Attempts to fetch a transaction from the mempool cache.
    pub fn get_transaction(&self, hash: &UInt256) -> Option<Transaction> {
        self.transactions_by_hash.read().peek(hash).cloned()
    }

    /// Records a block and its header for quick access by hash or index.
    ///
    /// The tip trackers only advance when the height actually entered the
    /// bounded index window, so a refused far-future height cannot advertise
    /// itself as the local tip.
    ///
    /// Caching the body is best effort: when the shared block cache budget
    /// cannot hold it, the hash, header and tip are recorded all the same and
    /// the body is left to the persistent store.
    ///
    /// # Lock Ordering
    ///
    /// This method acquires locks in the correct order: hashes_by_index,
    /// headers_by_index, then blocks_by_hash.
    pub fn insert_block(&self, block: Block) -> IoResult<UInt256> {
        let header = block.header.clone();
        let index = header.index();
        let hash = block.try_hash()?;

        // Lock order: 1. hashes_by_index, 2. headers_by_index, 3. blocks_by_hash
        let indexed = self.hashes_by_index.write().insert(index, hash);
        self.headers_by_index.write().insert(index, Some(header));
        if !self.blocks_by_hash.write().insert(hash, block) {
            tracing::debug!(
                target: "neo::ledger",
                index,
                %hash,
                "block cache budget cannot hold this block body; not cached"
            );
        }

        match indexed {
            WindowInsert::Indexed => self.record_tip(index),
            WindowInsert::Stale => {
                tracing::debug!(
                    target: "neo::ledger",
                    index,
                    %hash,
                    "block predates the retained ledger window; body cached by hash only"
                );
            }
            WindowInsert::TooFarAhead => {
                tracing::warn!(
                    target: "neo::ledger",
                    index,
                    %hash,
                    capacity = self.block_capacity,
                    "refusing to index a block too far ahead of the retained ledger window"
                );
            }
        }

        Ok(hash)
    }

    /// Inserts `block` into the ledger cache and re-anchors the sliding window
    /// if the block jumped past `current_height`, avoiding a speculative deep
    /// clone of `block` on sequential live blocks.
    pub fn insert_or_reanchor_block(&self, block: Block) -> IoResult<UInt256> {
        let index = block.index();
        let current = self.current_height();
        if current > 0 && index > current.saturating_add(self.block_capacity as u32) {
            return self.reanchor_to_tip(block);
        }
        let header = block.header.clone();
        let hash = block.try_hash()?;
        let indexed = self.hashes_by_index.write().insert(index, hash);
        if indexed == WindowInsert::TooFarAhead {
            return self.reanchor_to_tip(block);
        }
        self.headers_by_index.write().insert(index, Some(header));
        if !self.blocks_by_hash.write().insert(hash, block) {
            tracing::debug!(
                target: "neo::ledger",
                index,
                %hash,
                "block cache budget cannot hold this block body; not cached"
            );
        }
        if indexed == WindowInsert::Indexed {
            self.record_tip(index);
        }
        Ok(hash)
    }

    /// Re-anchors the bounded height and header windows to a durably persisted
    /// chain tip after an offline archive or fast-sync jump that bypassed
    /// runtime cache insertion.
    ///
    /// Preserves lock ordering: `hashes_by_index` -> `headers_by_index` -> `blocks_by_hash`.
    pub fn reanchor_to_tip(&self, block: Block) -> IoResult<UInt256> {
        let header = block.header.clone();
        let index = header.index();
        let hash = block.try_hash()?;

        self.hashes_by_index.write().reanchor(index, hash);
        self.headers_by_index.write().reanchor(index, Some(header));
        let _ = self.blocks_by_hash.write().insert(hash, block);
        self.best_height.store(index, Ordering::Release);
        self.best_header.store(index, Ordering::Release);
        Ok(hash)
    }

    /// Records a batch of `(block_hash, block)` entries under one write-lock pass per
    /// index map while preserving the global lock ordering (`hashes_by_index` ->
    /// `headers_by_index` -> `blocks_by_hash`).
    pub fn insert_blocks_batch(&self, blocks: Vec<(UInt256, Block)>) {
        if blocks.is_empty() {
            return;
        }
        let mut max_indexed: Option<u32> = None;
        {
            let mut hashes = self.hashes_by_index.write();
            for (hash, block) in &blocks {
                let index = block.index();
                match hashes.insert(index, *hash) {
                    WindowInsert::Indexed => {
                        max_indexed = Some(max_indexed.map_or(index, |cur| cur.max(index)));
                    }
                    WindowInsert::Stale => {
                        tracing::debug!(
                            target: "neo::ledger",
                            index,
                            %hash,
                            "block predates the retained ledger window; body cached by hash only"
                        );
                    }
                    WindowInsert::TooFarAhead => {
                        tracing::warn!(
                            target: "neo::ledger",
                            index,
                            %hash,
                            capacity = self.block_capacity,
                            "refusing to index a block too far ahead of the retained ledger window"
                        );
                    }
                }
            }
        }
        {
            let mut headers = self.headers_by_index.write();
            for (_, block) in &blocks {
                headers.insert(block.index(), Some(block.header.clone()));
            }
        }
        {
            let mut bodies = self.blocks_by_hash.write();
            for (hash, block) in blocks {
                let index = block.index();
                if !bodies.insert(hash, block) {
                    tracing::debug!(
                        target: "neo::ledger",
                        index,
                        %hash,
                        "block cache budget cannot hold this block body; not cached"
                    );
                }
            }
        }
        if let Some(tip) = max_indexed {
            self.record_tip(tip);
        }
    }

    /// Retrieves a cached block by hash.
    pub fn get_block(&self, hash: &UInt256) -> Option<Block> {
        self.blocks_by_hash.read().get(hash).cloned()
    }

    /// Returns the block hash at the specified index when available.
    ///
    /// Heights evicted from the bounded window return `None`; read them from the
    /// persistent store instead.
    pub fn block_hash_at(&self, index: u32) -> Option<UInt256> {
        self.hashes_by_index
            .read()
            .get(index)
            .copied()
            .filter(|hash| *hash != UInt256::zero())
    }

    /// Stores an extensible payload in the cache, evicting the least recently
    /// used entry when the capacity is reached.
    pub fn insert_extensible(&self, mut payload: Extensible) -> IoResult<UInt256> {
        let hash = payload.try_hash()?;
        self.extensibles_by_hash.write().put(hash, payload);
        Ok(hash)
    }

    /// Tries to retrieve an extensible payload by hash.
    ///
    /// A hit promotes the entry, so frequently requested payloads survive
    /// eviction longer than one-off broadcasts.
    pub fn get_extensible(&self, hash: &UInt256) -> Option<Extensible> {
        self.extensibles_by_hash.write().get(hash).cloned()
    }

    /// Returns block hashes following `hash_start`, limited by `count`.
    pub fn block_hashes_from(&self, hash_start: &UInt256, count: usize) -> Vec<UInt256> {
        if count == 0 {
            return Vec::new();
        }

        let hashes = self.hashes_by_index.read();
        let Some(start_pos) = hashes.entries.iter().position(|hash| hash == hash_start) else {
            return Vec::new();
        };

        hashes
            .entries
            .iter()
            .skip(start_pos + 1)
            .filter(|hash| **hash != UInt256::zero())
            .take(count)
            .copied()
            .collect()
    }

    /// Returns the highest header index this context has observed.
    pub fn highest_header_index(&self) -> u32 {
        self.best_header.load(Ordering::Relaxed)
    }

    /// Indicates whether headers beyond the current block height are buffered.
    pub fn has_future_headers(&self) -> bool {
        self.highest_header_index() > self.current_height()
    }

    /// Returns headers starting at `index_start`, up to `count` entries.
    ///
    /// Returns an empty vector when `index_start` predates the retained window:
    /// the window only serves recent headers, the store serves history.
    pub fn headers_from_index(&self, index_start: u32, count: usize) -> Vec<Header> {
        if count == 0 {
            return Vec::new();
        }

        let headers = self.headers_by_index.read();
        let Some(offset) = headers.offset_of(index_start) else {
            return Vec::new();
        };
        let mut collected = Vec::with_capacity(count.min(headers.entries.len() - offset));

        for entry in headers.entries.range(offset..) {
            if collected.len() >= count {
                break;
            }
            match entry {
                Some(header) => collected.push(header.clone()),
                None => break,
            }
        }

        collected
    }

    /// Returns all transaction hashes currently tracked by the mempool cache.
    pub fn mempool_transaction_hashes(&self) -> Vec<UInt256> {
        self.transactions_by_hash
            .read()
            .iter()
            .map(|(hash, _)| *hash)
            .collect()
    }
}

#[cfg(test)]
mod tests;
