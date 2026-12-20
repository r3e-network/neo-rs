//! Reference counting implementation for the Neo VM.
//!
//! This module mirrors `Neo.VM.ReferenceCounter` at neo-vm v3.10.1. The
//! counter only holds the total number of stack references; every compound
//! item carries its own `StackReferences` value, exactly like
//! `CompoundType.StackReferences` in the C# code base. There are no
//! parent/child edges, no zero-referred candidates and no collection pass:
//!
//! * `AddStackReference(item, count)` adds `count` to the total. A compound
//!   item also adds `count` to its own `StackReferences`, and when that makes
//!   it referenced for the first time, every sub item receives one reference.
//! * `RemoveStackReference(item)` subtracts one from the total, except for a
//!   compound item that is not stack referenced, which is left untouched. A
//!   compound item whose `StackReferences` reaches zero releases one reference
//!   of every sub item.
//! * `PostExecuteInstruction` compares the total with `MaxStackSize`.
//!
//! A value that can reach itself is therefore never released by the counter.
//!
//! The C# methods recurse into the sub items. Here the same walk runs on an
//! explicit work stack, because a single instruction can release and activate
//! a chain that is about two thousand compound items deep.

use crate::error::{VmError, VmResult};
use crate::stack_item::StackItem;
use crate::stack_item::compound::{CompoundInner, drop_compound_children};
use crate::stack_item::map::MapInner;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Weak};

/// The sub items of a compound item whose stack-reference state just changed.
///
/// Only compound sub items can make the walk go deeper, so they are kept in
/// `SubItems` order while the other sub items are only counted. The snapshot is
/// taken under the lock of the owning item and used after that lock is
/// released, so a container that holds itself is never locked twice.
#[derive(Debug, Default)]
pub(crate) struct SubItems {
    /// Number of sub items that are not compound items.
    pub(crate) primitives: usize,
    /// The compound sub items, in `SubItems` order.
    pub(crate) compounds: Vec<StackItem>,
}

impl SubItems {
    /// Takes a snapshot of the given sub items.
    pub(crate) fn collect<'a>(items: impl IntoIterator<Item = &'a StackItem>) -> Self {
        let mut sub_items = Self::default();
        for item in items {
            match item {
                StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_) => {
                    sub_items.compounds.push(item.clone());
                }
                _ => sub_items.primitives += 1,
            }
        }
        sub_items
    }
}

/// Outcome of removing one stack reference from a compound item.
#[derive(Debug)]
pub(crate) enum StackReferenceRelease {
    /// The item was not stack referenced; nothing changed.
    NotReferenced,
    /// One reference was removed and the item is still stack referenced.
    StillReferenced,
    /// The last reference was removed; the sub items must be released.
    Unreferenced(SubItems),
}

/// Adds `count` to the `StackReferences` of a compound item. Returns the sub
/// items when the item became stack referenced by this call.
fn add_compound_references(item: &StackItem, count: usize) -> Option<SubItems> {
    match item {
        StackItem::Array(array) => array.add_stack_references(count),
        StackItem::Struct(structure) => structure.add_stack_references(count),
        StackItem::Map(map) => map.add_stack_references(count),
        _ => None,
    }
}

/// Removes one from the `StackReferences` of a compound item. Returns `None`
/// for an item that is not a compound item.
fn remove_compound_reference(item: &StackItem) -> Option<StackReferenceRelease> {
    match item {
        StackItem::Array(array) => Some(array.remove_stack_reference()),
        StackItem::Struct(structure) => Some(structure.remove_stack_reference()),
        StackItem::Map(map) => Some(map.remove_stack_reference()),
        _ => None,
    }
}

/// Adds `count` to the `StackReferences` of a compound item without touching
/// its sub items (C# `CompoundType.StackReferences++`).
pub(crate) fn add_raw_stack_references(item: &StackItem, count: usize) {
    match item {
        StackItem::Array(array) => array.increment_stack_references(count),
        StackItem::Struct(structure) => structure.increment_stack_references(count),
        StackItem::Map(map) => map.increment_stack_references(count),
        _ => {}
    }
}

/// Removes `count` from the `StackReferences` of a compound item without
/// touching its sub items (C# `CompoundType.StackReferences--`).
pub(crate) fn remove_raw_stack_references(item: &StackItem, count: usize) {
    match item {
        StackItem::Array(array) => array.decrement_stack_references(count),
        StackItem::Struct(structure) => structure.decrement_stack_references(count),
        StackItem::Map(map) => map.decrement_stack_references(count),
        _ => {}
    }
}

enum WeakCompound {
    Compound(Weak<Mutex<CompoundInner>>),
    Map(Weak<Mutex<MapInner>>),
}

impl WeakCompound {
    #[inline]
    fn strong_count(&self) -> usize {
        match self {
            Self::Compound(w) => w.strong_count(),
            Self::Map(w) => w.strong_count(),
        }
    }
}

#[derive(Default)]
struct TrackedCompounds {
    entries: Vec<WeakCompound>,
    next_compact_at: usize,
}

impl TrackedCompounds {
    const INITIAL_COMPACT_AT: usize = 4096;

    fn push(&mut self, weak: WeakCompound) {
        self.entries.push(weak);
        let threshold = self.next_compact_at.max(Self::INITIAL_COMPACT_AT);
        if self.entries.len() >= threshold {
            self.entries.retain(|w| w.strong_count() > 0);
            self.next_compact_at = (self.entries.len() * 2).max(Self::INITIAL_COMPACT_AT);
        }
    }
}

static NEXT_ENGINE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug)]
struct ReferenceCounterInner {
    /// Total number of stack references. Signed like the C# `int`, so that an
    /// unbalanced release shows up as a negative value instead of wrapping.
    references_count: AtomicIsize,
    /// Set once any compound object has been registered, letting pure-primitive
    /// runs skip locking `tracked_compounds` during reset and teardown.
    has_tracked_compounds: AtomicBool,
    /// Weak handles to compound objects touched by this counter so unreachable
    /// `Arc` reference cycles can be broken when the engine tears down.
    tracked_compounds: Mutex<TrackedCompounds>,
    /// Unique identifier for this counter to avoid duplicate tracking on `UNPACK`.
    /// Rotated on `try_reset_in_place` so compounds surviving across pooled engine
    /// reuse are re-registered if they participate in a new cycle.
    engine_id: std::sync::atomic::AtomicU64,
}

/// Tracks references to VM stack items.
#[derive(Clone, Debug)]
pub struct ReferenceCounter {
    inner: Arc<ReferenceCounterInner>,
}

impl std::fmt::Debug for TrackedCompounds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackedCompounds")
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl ReferenceCounter {
    /// Creates a new reference counter.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ReferenceCounterInner {
                references_count: AtomicIsize::new(0),
                has_tracked_compounds: AtomicBool::new(false),
                tracked_compounds: Mutex::new(TrackedCompounds::default()),
                engine_id: std::sync::atomic::AtomicU64::new(
                    NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed),
                ),
            }),
        }
    }

    /// Registers a compound stack item for cycle breaking on engine teardown.
    #[inline(always)]
    pub(crate) fn track_compound(&self, item: &StackItem) {
        let engine_id = self.inner.engine_id.load(Ordering::Relaxed);
        let weak = match item {
            StackItem::Array(array) => {
                if !array.mark_tracked_for_engine(engine_id) {
                    return;
                }
                WeakCompound::Compound(array.downgrade())
            }
            StackItem::Struct(structure) => {
                if !structure.mark_tracked_for_engine(engine_id) {
                    return;
                }
                WeakCompound::Compound(structure.downgrade())
            }
            StackItem::Map(map) => {
                if !map.mark_tracked_for_engine(engine_id) {
                    return;
                }
                WeakCompound::Map(map.downgrade())
            }
            _ => return,
        };
        self.inner.tracked_compounds.lock().push(weak);
        self.inner
            .has_tracked_compounds
            .store(true, Ordering::Release);
    }

    /// Returns the total number of references currently tracked.
    #[inline]
    pub fn count(&self) -> usize {
        usize::try_from(self.signed_count()).unwrap_or(0)
    }

    /// Returns the total as the signed value the limit check compares. A
    /// negative value means more references were released than added.
    #[inline]
    pub fn signed_count(&self) -> isize {
        self.inner.references_count.load(Ordering::Relaxed)
    }

    #[inline]
    fn increase(&self, count: usize) {
        self.inner
            .references_count
            .fetch_add(count as isize, Ordering::Relaxed);
    }

    /// Adds to the total reference count without touching any item.
    ///
    /// neo-vm v3.11.2 `ReferenceCounter.Inc`. Used together with
    /// [`crate::evaluation_stack::EvaluationStack::push_item_counted`] when a
    /// handler pushes a compound item whose references it already accounted for.
    #[inline]
    pub fn inc(&self, count: i64) {
        self.inner.references_count.fetch_add(
            isize::try_from(count).unwrap_or(isize::MAX),
            Ordering::Relaxed,
        );
    }

    /// Subtracts from the total reference count without touching any item.
    ///
    /// neo-vm v3.11.2 `ReferenceCounter.Dec`.
    #[inline]
    pub fn dec(&self, count: i64) {
        self.inner.references_count.fetch_sub(
            isize::try_from(count).unwrap_or(isize::MAX),
            Ordering::Relaxed,
        );
    }

    /// Adds a signed delta directly to the reference counter in one atomic update.
    #[inline(always)]
    pub(crate) fn add_signed(&self, delta: isize) {
        if delta != 0 {
            self.inner
                .references_count
                .fetch_add(delta, Ordering::Relaxed);
        }
    }

    /// Resets the counter to zero in-place when it is exclusively shared by
    /// the engine and its empty result stack, avoiding an `Arc` reallocation
    /// across `ExecutionEngine::reset_for_reuse`.
    #[inline]
    pub(crate) fn try_reset_in_place(&self) -> bool {
        if Arc::strong_count(&self.inner) <= 2 {
            self.inner.references_count.store(0, Ordering::Relaxed);
            if self
                .inner
                .has_tracked_compounds
                .swap(false, Ordering::AcqRel)
            {
                let mut guard = self.inner.tracked_compounds.lock();
                guard.next_compact_at = 0;
                guard.entries.clear();
            }
            self.inner.engine_id.store(
                NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed),
                Ordering::Relaxed,
            );
            true
        } else {
            false
        }
    }

    /// Breaks unreachable `Arc` reference cycles among tracked compound items.
    ///
    /// Must be called after the engine clears its invocation stack, result
    /// stack, and `uncaught_exception`. Subgraphs still referenced externally
    /// (e.g., cloned out of `result_stack` before engine drop) are untouched.
    pub(crate) fn break_unreachable_cycles(&self) {
        #[derive(Clone)]
        enum LiveNode {
            Compound(Arc<Mutex<CompoundInner>>),
            Map(Arc<Mutex<MapInner>>),
        }

        impl LiveNode {
            #[inline]
            fn key(&self) -> (u8, usize) {
                match self {
                    Self::Compound(arc) => (0, Arc::as_ptr(arc) as usize),
                    Self::Map(arc) => (1, Arc::as_ptr(arc) as usize),
                }
            }

            #[inline]
            fn strong_count(&self) -> usize {
                match self {
                    Self::Compound(arc) => Arc::strong_count(arc),
                    Self::Map(arc) => Arc::strong_count(arc),
                }
            }

            #[inline]
            fn from_item(item: &StackItem) -> Option<Self> {
                match item {
                    StackItem::Array(a) => a.downgrade().upgrade().map(Self::Compound),
                    StackItem::Struct(s) => s.downgrade().upgrade().map(Self::Compound),
                    StackItem::Map(m) => m.downgrade().upgrade().map(Self::Map),
                    _ => None,
                }
            }

            fn take_items(&self) -> Vec<StackItem> {
                match self {
                    Self::Compound(arc) => std::mem::take(&mut arc.lock().items),
                    Self::Map(arc) => {
                        let entries = std::mem::take(&mut arc.lock().items);
                        let mut items = Vec::with_capacity(entries.len() * 2);
                        for (k, v) in entries {
                            if k.may_contain_compounds() {
                                items.push(k);
                            }
                            if v.may_contain_compounds() {
                                items.push(v);
                            }
                        }
                        items
                    }
                }
            }
        }

        if !self
            .inner
            .has_tracked_compounds
            .swap(false, Ordering::AcqRel)
        {
            return;
        }
        let tracked = {
            let mut guard = self.inner.tracked_compounds.lock();
            guard.next_compact_at = 0;
            std::mem::take(&mut guard.entries)
        };
        if tracked.is_empty() {
            return;
        }

        let mut live: Vec<LiveNode> = Vec::new();
        let mut ptr_to_idx: FxHashMap<(u8, usize), usize> = FxHashMap::default();

        for weak in tracked {
            let node = match weak {
                WeakCompound::Compound(w) => w.upgrade().map(LiveNode::Compound),
                WeakCompound::Map(w) => w.upgrade().map(LiveNode::Map),
            };
            if let Some(node) = node {
                let key = node.key();
                if let std::collections::hash_map::Entry::Vacant(entry) = ptr_to_idx.entry(key) {
                    let idx = live.len();
                    entry.insert(idx);
                    live.push(node);
                }
            }
        }

        if live.is_empty() {
            return;
        }

        // Phase 1: Discover all transitively reachable compound children and build adjacency edges.
        // Only usize indices are retained in `edges` so `strong_count()` stays exact in Phase 2.
        let mut edges: Vec<Vec<usize>> = Vec::new();
        let mut idx = 0usize;
        while idx < live.len() {
            let current = live[idx].clone();
            let mut node_edges = Vec::new();
            let mut push_child = |item: &StackItem| {
                if let Some(child_node) = LiveNode::from_item(item) {
                    let key = child_node.key();
                    let child_idx = if let Some(&existing) = ptr_to_idx.get(&key) {
                        existing
                    } else {
                        let new_idx = live.len();
                        ptr_to_idx.insert(key, new_idx);
                        live.push(child_node);
                        new_idx
                    };
                    node_edges.push(child_idx);
                }
            };
            match current {
                LiveNode::Compound(arc) => {
                    let inner = arc.lock();
                    for item in &inner.items {
                        push_child(item);
                    }
                }
                LiveNode::Map(arc) => {
                    let inner = arc.lock();
                    for (k, v) in inner.items.iter() {
                        push_child(k);
                        push_child(v);
                    }
                }
            }
            edges.push(node_edges);
            idx += 1;
        }

        // Phase 2: Compute external reference counts by subtracting our local `live` hold (1)
        // and all discovered internal edges between `live` nodes.
        let mut ext_rc: Vec<usize> = live
            .iter()
            .map(|node| node.strong_count().saturating_sub(1))
            .collect();
        for node_edges in &edges {
            for &child_idx in node_edges {
                ext_rc[child_idx] = ext_rc[child_idx].saturating_sub(1);
            }
        }

        // Phase 3: Mark all nodes reachable from any external reference.
        let mut reachable = vec![false; live.len()];
        let mut queue = Vec::new();
        for (i, &rc) in ext_rc.iter().enumerate() {
            if rc > 0 {
                reachable[i] = true;
                queue.push(i);
            }
        }
        while let Some(curr) = queue.pop() {
            for &next in &edges[curr] {
                if !reachable[next] {
                    reachable[next] = true;
                    queue.push(next);
                }
            }
        }

        // Phase 4: Iteratively drain every unreachable cycle node after releasing its mutex.
        for (i, node) in live.iter().enumerate() {
            if !reachable[i] {
                let items = node.take_items();
                if !items.is_empty() {
                    drop_compound_children(items);
                }
            }
        }
    }

    #[inline]
    fn decrease(&self, count: usize) {
        // No underflow guard on purpose: neo-vm v3.11.2 makes counter-only
        // adjustments (`Inc`/`Dec`, `PushItemCounted`) part of the accounting,
        // and its `int` total may legitimately go negative.
        self.inner
            .references_count
            .fetch_sub(count as isize, Ordering::Relaxed);
    }

    /// Adds `count` stack references for the supplied item.
    ///
    /// neo-vm v3.10.1 `ReferenceCounter.AddStackReference`.
    #[inline]
    pub fn add_stack_reference(&self, item: &StackItem, count: usize) {
        self.increase(count);
        if let Some(sub_items) = add_compound_references(item, count) {
            self.track_compound(item);
            self.add_sub_items(sub_items);
        }
    }

    /// Gives one reference to every sub item of a compound item that just
    /// became stack referenced, going deeper wherever a sub item becomes
    /// stack referenced in turn.
    fn add_sub_items(&self, sub_items: SubItems) {
        self.increase(sub_items.primitives);
        if sub_items.compounds.is_empty() {
            return;
        }
        let mut pending = vec![sub_items.compounds.into_iter()];
        while let Some(siblings) = pending.last_mut() {
            let Some(item) = siblings.next() else {
                pending.pop();
                continue;
            };
            self.increase(1);
            if let Some(sub_items) = add_compound_references(&item, 1) {
                self.track_compound(&item);
                self.increase(sub_items.primitives);
                pending.push(sub_items.compounds.into_iter());
            }
        }
    }

    /// Removes a single stack reference for the supplied item.
    ///
    /// neo-vm v3.10.1 `ReferenceCounter.RemoveStackReference`.
    #[inline]
    pub fn remove_stack_reference(&self, item: &StackItem) {
        match remove_compound_reference(item) {
            None | Some(StackReferenceRelease::StillReferenced) => self.decrease(1),
            Some(StackReferenceRelease::NotReferenced) => {}
            Some(StackReferenceRelease::Unreferenced(sub_items)) => {
                self.decrease(1);
                self.remove_sub_items(sub_items);
            }
        }
    }

    /// Releases one reference of every sub item of a compound item that just
    /// stopped being stack referenced, going deeper wherever a sub item stops
    /// being stack referenced in turn. CLEARITEMS releases the sub items it
    /// removed the same way.
    pub(crate) fn remove_sub_items(&self, sub_items: SubItems) {
        self.decrease(sub_items.primitives);
        if sub_items.compounds.is_empty() {
            return;
        }
        let mut pending = vec![sub_items.compounds.into_iter()];
        while let Some(siblings) = pending.last_mut() {
            let Some(item) = siblings.next() else {
                pending.pop();
                continue;
            };
            match remove_compound_reference(&item) {
                None | Some(StackReferenceRelease::StillReferenced) => self.decrease(1),
                Some(StackReferenceRelease::NotReferenced) => {}
                Some(StackReferenceRelease::Unreferenced(sub_items)) => {
                    self.decrease(1);
                    self.decrease(sub_items.primitives);
                    pending.push(sub_items.compounds.into_iter());
                }
            }
        }
    }

    /// Fails when the total exceeds `max_stack_size`.
    ///
    /// neo-vm v3.10.1 `ReferenceCounter.PostExecuteInstruction`.
    #[inline]
    pub fn post_execute_instruction(&self, max_stack_size: u32) -> VmResult<()> {
        let count = self.signed_count();
        if count > max_stack_size as isize {
            return Err(VmError::invalid_operation_msg(format!(
                "MaxStackSize exceed: {count}/{max_stack_size}"
            )));
        }
        Ok(())
    }

    /// Returns true when both handles refer to the same counter.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Default for ReferenceCounter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack_item::{Array, Map, Struct};

    fn array(items: Vec<StackItem>) -> (Array, StackItem) {
        let array = Array::new(items);
        (array.clone(), StackItem::Array(array))
    }

    #[test]
    fn primitives_count_once_per_reference() {
        let rc = ReferenceCounter::new();
        let item = StackItem::from_int(1);
        rc.add_stack_reference(&item, 1);
        rc.add_stack_reference(&StackItem::Null, 3);
        assert_eq!(rc.count(), 4);
        rc.remove_stack_reference(&item);
        assert_eq!(rc.count(), 3);
    }

    #[test]
    fn first_reference_adds_sub_items_and_last_reference_releases_them() {
        let rc = ReferenceCounter::new();
        let (inner, inner_item) = array(vec![StackItem::from_int(1), StackItem::from_int(2)]);
        let (outer, outer_item) = array(vec![inner_item, StackItem::Null]);

        rc.add_stack_reference(&outer_item, 1);
        // outer + inner + two integers + Null
        assert_eq!(rc.count(), 5);
        assert_eq!(outer.stack_references(), 1);
        assert_eq!(inner.stack_references(), 1);

        rc.add_stack_reference(&outer_item, 1);
        assert_eq!(rc.count(), 6);
        assert_eq!(outer.stack_references(), 2);
        assert_eq!(inner.stack_references(), 1);

        rc.remove_stack_reference(&outer_item);
        assert_eq!(rc.count(), 5);
        rc.remove_stack_reference(&outer_item);
        assert_eq!(rc.count(), 0);
        assert!(!outer.is_stack_referenced());
        assert!(!inner.is_stack_referenced());
    }

    #[test]
    fn removing_from_an_unreferenced_compound_changes_nothing() {
        let rc = ReferenceCounter::new();
        let (_, item) = array(vec![StackItem::from_int(1)]);
        rc.add_stack_reference(&StackItem::Null, 1);
        rc.remove_stack_reference(&item);
        assert_eq!(rc.count(), 1);
    }

    #[test]
    fn map_sub_items_are_keys_and_values() {
        let rc = ReferenceCounter::new();
        let (_, value) = array(vec![StackItem::Null]);
        let map = Map::new(Vec::new());
        map.set(StackItem::from_int(1), value).expect("set");
        map.set(StackItem::from_int(2), StackItem::from_int(3))
            .expect("set");
        let item = StackItem::Map(map);

        rc.add_stack_reference(&item, 1);
        // map + 2 keys + array + Null + integer
        assert_eq!(rc.count(), 6);
        rc.remove_stack_reference(&item);
        assert_eq!(rc.count(), 0);
    }

    #[test]
    fn a_value_that_holds_itself_is_never_released() {
        let rc = ReferenceCounter::new();
        let (array, item) = array(Vec::new());
        rc.add_stack_reference(&item, 1);
        array.push(item.clone()).expect("push");
        rc.add_stack_reference(&item, 1);
        assert_eq!(rc.count(), 2);
        assert_eq!(array.stack_references(), 2);

        rc.remove_stack_reference(&item);
        assert_eq!(rc.count(), 1);
        assert_eq!(array.stack_references(), 1);
    }

    #[test]
    fn a_shared_sub_item_is_counted_once_per_referenced_parent() {
        let rc = ReferenceCounter::new();
        let (shared, shared_item) = array(vec![StackItem::from_int(7)]);
        let structure = Struct::new(vec![shared_item.clone(), shared_item.clone()]);
        let item = StackItem::Struct(structure);

        rc.add_stack_reference(&item, 1);
        // struct + shared (twice) + the integer (once)
        assert_eq!(rc.count(), 4);
        assert_eq!(shared.stack_references(), 2);
        rc.remove_stack_reference(&item);
        assert_eq!(rc.count(), 0);
        assert!(!shared.is_stack_referenced());
    }

    #[test]
    fn a_deep_chain_is_walked_without_recursion() {
        const DEPTH: usize = 100_000;
        let handle = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let rc = ReferenceCounter::new();
                let mut head = StackItem::Array(Array::new(Vec::new()));
                for _ in 1..DEPTH {
                    head = StackItem::Array(Array::new(vec![head]));
                }
                rc.add_stack_reference(&head, 1);
                let added = rc.count();
                rc.remove_stack_reference(&head);
                let removed = rc.count();

                // Take the chain apart link by link so that dropping it does
                // not recurse either.
                let mut next = Some(head);
                while let Some(StackItem::Array(array)) = next {
                    next = array.with_items_mut(Vec::pop);
                }
                (added, removed)
            })
            .expect("spawn");
        assert_eq!(handle.join().expect("join"), (DEPTH, 0));
    }

    #[test]
    fn an_unbalanced_release_can_drive_the_count_negative() {
        // neo-vm v3.11.2: the total is an `int` and `Inc`/`Dec`/`PushItemCounted`
        // may unbalance it, so a negative value is legal rather than a bug.
        let rc = ReferenceCounter::new();
        rc.remove_stack_reference(&StackItem::Null);
        assert_eq!(rc.signed_count(), -1);
    }

    #[test]
    fn the_limit_check_only_fails_above_the_limit() {
        let rc = ReferenceCounter::new();
        rc.add_stack_reference(&StackItem::Null, 2048);
        assert!(rc.post_execute_instruction(2048).is_ok());
        rc.add_stack_reference(&StackItem::Null, 1);
        let err = rc.post_execute_instruction(2048).expect_err("over limit");
        assert!(err.to_string().contains("MaxStackSize exceed: 2049/2048"));
    }
}
