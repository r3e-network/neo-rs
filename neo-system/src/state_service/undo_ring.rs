//! Bounded in-memory undo ring buffer for pruned path-based MPT (`0xf1`) proofs.
//!
//! In pruned mode (`full_state = false`), disk holds only the latest `0xf1`
//! `PathTrie`. By retaining the reverse pre-image deltas `(key, prev_value)` for
//! the most recent `K` committed blocks (default [`DEFAULT_PRUNED_UNDO_DEPTH`] = 128,
//! capped by [`DEFAULT_PRUNED_UNDO_MAX_BYTES`] = 64 MiB), historical `getproof`,
//! `getstate`, and `findstates` queries inside the window reconstruct the exact
//! historical `PathTrie` strictly in RAM via [`OverlayMptSnapshot`] without
//! touching disk or maintaining reference counts. Roots older than the window
//! fail closed with `StateProofError::UnknownStateRoot`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use neo_mpt::{MptError, MptResult, MptStoreSnapshot, PathTrie, Trie};
use neo_primitives::UInt256;
use parking_lot::RwLock;

/// Default number of recent blocks retained in the pruned-mode undo ring buffer.
pub const DEFAULT_PRUNED_UNDO_DEPTH: usize = 128;

/// Default total heap cap for retained undo deltas (64 MiB).
pub const DEFAULT_PRUNED_UNDO_MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
struct UndoBlockEntry {
    height: u32,
    prev_root: UInt256,
    new_root: UInt256,
    reverse_changes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    estimated_bytes: usize,
}

/// Thread-safe bounded ring buffer of reverse state deltas for recent blocks.
#[derive(Debug)]
pub struct StateUndoRing {
    max_depth: usize,
    max_bytes: usize,
    inner: RwLock<UndoRingInner>,
}

#[derive(Debug, Default)]
struct UndoRingInner {
    entries: VecDeque<UndoBlockEntry>,
    total_bytes: usize,
}

impl Default for StateUndoRing {
    fn default() -> Self {
        Self::new(DEFAULT_PRUNED_UNDO_DEPTH, DEFAULT_PRUNED_UNDO_MAX_BYTES)
    }
}

impl StateUndoRing {
    /// Creates an empty undo ring capped at `max_depth` blocks and `max_bytes`.
    #[must_use]
    pub fn new(max_depth: usize, max_bytes: usize) -> Self {
        Self {
            max_depth,
            max_bytes,
            inner: RwLock::new(UndoRingInner::default()),
        }
    }

    /// Returns the maximum number of recent blocks retained in this undo ring.
    #[inline]
    #[must_use]
    pub const fn max_depth(&self) -> usize {
        self.max_depth
    }

    /// Records the reverse pre-image changes that roll `new_root` back to `prev_root`.
    ///
    /// Evicts oldest blocks once either `max_depth` or `max_bytes` would be exceeded.
    /// If a single block's reverse delta alone exceeds `max_bytes`, older entries are
    /// cleared and the oversized block is skipped so memory remains strictly bounded.
    pub fn record_block(
        &self,
        height: u32,
        prev_root: UInt256,
        new_root: UInt256,
        reverse_changes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) {
        if self.max_depth == 0 || self.max_bytes == 0 {
            return;
        }
        let estimated_bytes = reverse_changes.iter().fold(0usize, |acc, (k, v)| {
            acc.saturating_add(k.len())
                .saturating_add(v.as_ref().map_or(0, Vec::len))
                .saturating_add(32)
        });
        let mut inner = self.inner.write();
        if estimated_bytes > self.max_bytes {
            // A gap in the chain invalidates older undo entries relative to tip.
            inner.entries.clear();
            inner.total_bytes = 0;
            return;
        }
        if let Some(back) = inner.entries.back()
            && (height != back.height.saturating_add(1) || prev_root != back.new_root)
        {
            // Non-contiguous commit resets the ring to keep rollback mathematically exact.
            inner.entries.clear();
            inner.total_bytes = 0;
        }
        while !inner.entries.is_empty()
            && (inner.entries.len() >= self.max_depth
                || inner.total_bytes.saturating_add(estimated_bytes) > self.max_bytes)
        {
            if let Some(old) = inner.entries.pop_front() {
                inner.total_bytes = inner.total_bytes.saturating_sub(old.estimated_bytes);
            }
        }
        inner.total_bytes = inner.total_bytes.saturating_add(estimated_bytes);
        inner.entries.push_back(UndoBlockEntry {
            height,
            prev_root,
            new_root,
            reverse_changes,
            estimated_bytes,
        });
    }

    /// Clears all retained undo entries (used on gaps, batch folding, or replay).
    pub fn clear(&self) {
        let mut inner = self.inner.write();
        inner.entries.clear();
        inner.total_bytes = 0;
    }

    /// Returns the number of block undo entries currently retained.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.read().entries.len()
    }

    /// Returns `true` when no undo entries are currently retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.read().entries.is_empty()
    }

    /// Returns the estimated total heap bytes retained by undo entries.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.inner.read().total_bytes
    }

    /// Collects deduplicated reverse deltas needed to roll `tip_root` back to
    /// `target_root`, or `None` if `target_root` is outside the retained window.
    ///
    /// Starting from any ring entry whose `new_root == tip_root` (not only the
    /// newest entry) allows readers pinned to a slightly older snapshot to
    /// reconstruct historical roots without spurious `UnknownStateRoot` errors.
    #[must_use]
    pub fn rollback_ops_for_root(
        &self,
        tip_root: UInt256,
        target_root: UInt256,
    ) -> Option<Vec<(Vec<u8>, Option<Vec<u8>>)>> {
        if tip_root == target_root {
            return Some(Vec::new());
        }
        let inner = self.inner.read();
        let start_idx = inner
            .entries
            .iter()
            .rposition(|entry| entry.new_root == tip_root)?;
        let mut dedup: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        for entry in inner.entries.iter().take(start_idx + 1).rev() {
            for (k, v) in &entry.reverse_changes {
                dedup.insert(k.clone(), v.clone());
            }
            if entry.prev_root == target_root {
                return Some(dedup.into_iter().collect());
            }
        }
        None
    }
}

/// Read-through, write-in-RAM [`MptStoreSnapshot`] overlay over a read-only base.
///
/// Guarantees historical reconstruction never mutates the underlying store.
pub struct OverlayMptSnapshot<B: MptStoreSnapshot> {
    base: Arc<B>,
    overlay: RwLock<HashMap<Vec<u8>, Option<Vec<u8>>>>,
}

impl<B: MptStoreSnapshot> std::fmt::Debug for OverlayMptSnapshot<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverlayMptSnapshot")
            .field("overlay_entries", &self.overlay.read().len())
            .finish_non_exhaustive()
    }
}

impl<B: MptStoreSnapshot> OverlayMptSnapshot<B> {
    /// Wraps `base` with an empty in-memory write overlay.
    #[must_use]
    pub fn new(base: Arc<B>) -> Self {
        Self {
            base,
            overlay: RwLock::new(HashMap::new()),
        }
    }
}

impl<B: MptStoreSnapshot> MptStoreSnapshot for OverlayMptSnapshot<B> {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        if let Some(entry) = self.overlay.read().get(key) {
            return Ok(entry.clone());
        }
        self.base.try_get(key)
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.overlay.write().insert(key, Some(value));
        Ok(())
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.overlay.write().insert(key, None);
        Ok(())
    }
}

/// Reconstructs a verified read-only [`PathTrie`] at `target_root` entirely in
/// memory by applying `reverse_ops` onto the tip trie backed by `base`.
///
/// Returns `Ok(None)` if `base` does not hold `tip_root`, or `Err` if applying
/// the reverse deltas fails to produce the exact `target_root` digest.
pub fn reconstruct_path_trie_at_root<B: MptStoreSnapshot>(
    base: Arc<B>,
    tip_root: UInt256,
    target_root: UInt256,
    reverse_ops: &[(Vec<u8>, Option<Vec<u8>>)],
) -> MptResult<Option<PathTrie<OverlayMptSnapshot<B>>>> {
    let overlay = Arc::new(OverlayMptSnapshot::new(base));
    let Some(mut trie) = PathTrie::open_verified(overlay, tip_root)? else {
        return Ok(None);
    };
    if !reverse_ops.is_empty() {
        trie.apply_batch(reverse_ops)?;
        trie.commit()?;
    }
    let reconstructed = trie
        .root_hash()
        .unwrap_or_else(Trie::<OverlayMptSnapshot<B>>::empty_root_hash);
    if reconstructed != target_root {
        return Err(MptError::invalid(format!(
            "undo reconstruction root {reconstructed} does not match requested target {target_root}"
        )));
    }
    Ok(Some(trie))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_mpt::MemorySnapshot;

    #[test]
    fn undo_ring_reconstructs_recent_roots_and_evicts_past_depth_cap() {
        let base = Arc::new(MemorySnapshot::new());
        let mut tip_trie = PathTrie::new(Arc::clone(&base));
        let empty = Trie::<MemorySnapshot>::empty_root_hash();
        let ring = StateUndoRing::new(4, DEFAULT_PRUNED_UNDO_MAX_BYTES);

        let mut roots = vec![empty];
        let mut live: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
        let mut prev_root = empty;

        for h in 1..=6u32 {
            let k = vec![0x01, h as u8];
            let shared = vec![0x09, 0x00];
            let shared_val = vec![h as u8; 4];

            let reverse = vec![
                (k.clone(), live.get(&k).cloned()),
                (shared.clone(), live.get(&shared).cloned()),
            ];
            let fwd = vec![
                (k.clone(), Some(vec![h as u8])),
                (shared.clone(), Some(shared_val.clone())),
            ];
            live.insert(k, vec![h as u8]);
            live.insert(shared, shared_val);

            tip_trie.apply_batch(&fwd).expect("apply");
            tip_trie.commit().expect("commit");
            let new_root = tip_trie.root_hash().expect("root");
            ring.record_block(h, prev_root, new_root, reverse);
            roots.push(new_root);
            prev_root = new_root;
        }

        assert_eq!(ring.len(), 4);
        let tip = *roots.last().expect("tip");

        // Retained window covers roots[2..=6] (4 undo transitions back from tip 6).
        for (h, &target) in roots.iter().enumerate().take(7).skip(2) {
            let ops = ring
                .rollback_ops_for_root(tip, target)
                .expect("target inside window");
            let mut rebuilt = reconstruct_path_trie_at_root(Arc::clone(&base), tip, target, &ops)
                .expect("reconstruct")
                .expect("present");
            assert_eq!(rebuilt.root_hash(), Some(target));
            assert_eq!(
                rebuilt.get(&[0x09, 0x00]).expect("get"),
                Some(vec![h as u8; 4])
            );
            // Underlying tip store must stay untouched.
            assert_eq!(
                tip_trie.get(&[0x09, 0x00]).expect("tip get"),
                Some(vec![6u8; 4])
            );
        }

        // Heights 0 and 1 were evicted past depth 4.
        assert!(ring.rollback_ops_for_root(tip, roots[1]).is_none());
        assert!(ring.rollback_ops_for_root(tip, roots[0]).is_none());
    }

    #[test]
    fn commit_handlers_pruned_mode_populates_undo_ring_and_skips_rollbacks() {
        use crate::state_service::commit_handlers::StateServiceCommitHandlers;
        use neo_storage::persistence::providers::MemoryStore;
        use neo_storage::persistence::{Store, StoreCache};
        use neo_storage::types::{StorageItem, StorageKey};

        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cache = Arc::new(StoreCache::new(Arc::clone(&store)));
        let handlers = StateServiceCommitHandlers::new_with_full_state(cache, true, false)
            .expect("pruned handlers");
        let key = StorageKey::new(7, vec![0x20, 0x01]);
        let raw_key = key.to_array();

        let make_block = |height: u32| {
            let mut header = neo_protocol::payloads::Header::new();
            header.set_index(height);
            neo_protocol::payloads::Block {
                header,
                transactions: Vec::new(),
            }
        };

        // Block 0 establishes the pruned baseline before incremental block 1.
        let mut sc0 = StoreCache::new_from_snapshot(store.snapshot());
        handlers.commit_block(0, sc0.data_cache()).expect("commit0");
        sc0.try_commit().expect("persist0");
        handlers.blockchain_committed_handler(None, &make_block(0));
        assert_eq!(handlers.undo_ring().len(), 1);

        // Block 1 adds key = b"v1".
        let mut sc1 = StoreCache::new_from_snapshot(store.snapshot());
        sc1.try_add(key.clone(), StorageItem::from_bytes(b"v1".to_vec()))
            .expect("add v1");
        handlers.commit_block(1, sc1.data_cache()).expect("commit1");
        sc1.try_commit().expect("persist1");
        handlers.blockchain_committed_handler(None, &make_block(1));
        let root1 = handlers.current_root_hash().expect("root1");
        assert_eq!(handlers.undo_ring().len(), 2);

        // Speculative block 2 rolls back and must NOT enter the undo ring.
        let mut sc_rb = StoreCache::new_from_snapshot(store.snapshot());
        sc_rb
            .try_update(key.clone(), StorageItem::from_bytes(b"bad".to_vec()))
            .expect("upd rb");
        handlers
            .commit_block(2, sc_rb.data_cache())
            .expect("commit rb");
        handlers.rollback().expect("rollback");
        assert_eq!(handlers.undo_ring().len(), 2);

        // Committed block 2 updates key = b"v2".
        let mut sc2 = StoreCache::new_from_snapshot(store.snapshot());
        sc2.try_update(key, StorageItem::from_bytes(b"v2".to_vec()))
            .expect("upd v2");
        handlers.commit_block(2, sc2.data_cache()).expect("commit2");
        sc2.try_commit().expect("persist2");
        handlers.blockchain_committed_handler(None, &make_block(2));
        let root2 = handlers.current_root_hash().expect("root2");
        assert_eq!(handlers.undo_ring().len(), 3);

        let ops = handlers
            .undo_ring()
            .rollback_ops_for_root(root2, root1)
            .expect("ops for root1");
        let base_store = Arc::new(StoreCache::new(Arc::clone(&store)));
        struct CacheMptSnap(Arc<StoreCache>);
        impl MptStoreSnapshot for CacheMptSnap {
            fn try_get(&self, k: &[u8]) -> MptResult<Option<Vec<u8>>> {
                let sk = StorageKey::from_prefix_and_suffix(
                    crate::state_service::commit_handlers::STATE_ROOT_STORAGE_ID,
                    crate::state_service::commit_handlers::PREFIX_TRIE_NODE,
                    k,
                );
                Ok(self.0.get(&sk).map(|item| item.value_bytes().into_owned()))
            }

            fn put(&self, _k: Vec<u8>, _v: Vec<u8>) -> MptResult<()> {
                Ok(())
            }

            fn delete(&self, _k: Vec<u8>) -> MptResult<()> {
                Ok(())
            }
        }
        let mut rebuilt =
            reconstruct_path_trie_at_root(Arc::new(CacheMptSnap(base_store)), root2, root1, &ops)
                .expect("reconstruct")
                .expect("found");
        assert_eq!(rebuilt.root_hash(), Some(root1));
        assert_eq!(rebuilt.get(&raw_key).expect("get"), Some(b"v1".to_vec()));
    }
}
