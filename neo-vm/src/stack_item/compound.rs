//! Shared state for the compound stack item types.
//!
//! [`Array`](super::Array) and [`Struct`](super::Struct) are the same value: an
//! ordered list of stack items with a read-only flag, a unique id that mirrors
//! reference equality and a stack reference counter (C# `CompoundType`). They
//! differ only in their type tag and in the diagnostics they report. The state
//! and every operation on it live here so that the behaviour is implemented
//! once instead of per wrapper.

use crate::error::{VmError, VmResult};
use crate::next_stack_item_id;
use crate::reference_counter::{StackReferenceRelease, SubItems};
use crate::stack_item::StackItem;
use parking_lot::Mutex;
use std::sync::Arc;

/// The state behind one compound stack item.
#[derive(Debug)]
pub(crate) struct CompoundInner {
    /// The items in the compound value.
    pub(crate) items: Vec<StackItem>,
    /// Number of stack references held on this value (C# `CompoundType.StackReferences`).
    ///
    /// Signed like the C# `int`: the dynamically priced handlers decrement it
    /// directly (UNPACK, VALUES), and a negative value still reads as
    /// stack-referenced.
    pub(crate) stack_references: isize,
    /// Indicates whether the value is read-only.
    pub(crate) is_read_only: bool,
    /// Diagnostic reported when the value is mutated after being frozen.
    pub(crate) read_only_msg: &'static str,
    /// Diagnostic reported when an item is popped from the empty value.
    pub(crate) empty_msg: &'static str,
    /// ID of the most recent `ReferenceCounter` tracking this compound (deduplicates `UNPACK`).
    pub(crate) tracked_engine_id: u64,
}

impl CompoundInner {
    /// Creates the state for a new compound value with the specified items.
    pub(crate) fn new(
        items: Vec<StackItem>,
        read_only_msg: &'static str,
        empty_msg: &'static str,
    ) -> Self {
        Self {
            items,
            stack_references: 0,
            is_read_only: false,
            read_only_msg,
            empty_msg,
            tracked_engine_id: 0,
        }
    }

    /// Rejects a mutation of a read-only value.
    #[inline]
    fn ensure_mutable(&self) -> VmResult<()> {
        if self.is_read_only {
            Err(VmError::invalid_operation_msg(
                self.read_only_msg.to_string(),
            ))
        } else {
            Ok(())
        }
    }

    /// Returns the item at `index`, if there is one.
    pub(crate) fn get(&self, index: usize) -> Option<StackItem> {
        self.items.get(index).cloned()
    }

    /// Sets the item at `index` and returns the item it displaced.
    ///
    /// The caller drops the returned item only after releasing the lock, since
    /// dropping a compound item may take other locks.
    pub(crate) fn set(&mut self, index: usize, item: StackItem) -> VmResult<StackItem> {
        if index >= self.items.len() {
            return Err(index_out_of_range(index));
        }

        self.ensure_mutable()?;
        Ok(std::mem::replace(&mut self.items[index], item))
    }

    /// Adds an item to the end of the value.
    pub(crate) fn push(&mut self, item: StackItem) -> VmResult<()> {
        self.ensure_mutable()?;
        self.items.push(item);
        Ok(())
    }

    /// Removes and returns the last item, failing if empty.
    pub(crate) fn pop(&mut self) -> VmResult<StackItem> {
        self.ensure_mutable()?;
        self.items
            .pop()
            .ok_or_else(|| VmError::invalid_operation_msg(self.empty_msg))
    }

    /// Inserts an item at `index`.
    pub(crate) fn insert(&mut self, index: usize, item: StackItem) -> VmResult<()> {
        if index > self.items.len() {
            return Err(index_out_of_range(index));
        }

        self.ensure_mutable()?;
        self.items.insert(index, item);
        Ok(())
    }

    /// Removes and returns the item at `index`.
    pub(crate) fn remove(&mut self, index: usize) -> VmResult<StackItem> {
        if index >= self.items.len() {
            return Err(index_out_of_range(index));
        }

        self.ensure_mutable()?;
        Ok(self.items.remove(index))
    }

    /// Empties the value and returns the items it held.
    ///
    /// The caller drops the returned items only after releasing the lock, since
    /// dropping a compound item may take other locks.
    pub(crate) fn clear(&mut self) -> VmResult<Vec<StackItem>> {
        self.ensure_mutable()?;
        Ok(std::mem::take(&mut self.items))
    }

    /// Reverses the order of the items.
    pub(crate) fn reverse(&mut self) -> VmResult<()> {
        self.ensure_mutable()?;
        self.items.reverse();
        Ok(())
    }

    /// Adds `count` stack references. Returns the sub items when this call made
    /// the value stack referenced.
    pub(crate) fn add_stack_references(&mut self, count: usize) -> Option<SubItems> {
        self.stack_references += count as isize;
        (self.stack_references == count as isize).then(|| SubItems::collect(&self.items))
    }

    /// Adds `count` stack references without touching any sub item.
    ///
    /// C# `CompoundType.StackReferences++` as used by the dynamically priced
    /// handlers: the handler accounts for the item and its sub items itself via
    /// `PushItemCounted`, so this must not propagate.
    pub(crate) fn inc_stack_references(&mut self, count: usize) {
        self.stack_references += count as isize;
    }

    /// Removes `count` stack references without touching any sub item.
    ///
    /// C# `CompoundType.StackReferences--` as used by UNPACK and VALUES.
    pub(crate) fn dec_stack_references(&mut self, count: usize) {
        self.stack_references -= count as isize;
    }

    /// Removes one stack reference, if the value is stack referenced.
    pub(crate) fn remove_stack_reference(&mut self) -> StackReferenceRelease {
        if self.stack_references == 0 {
            return StackReferenceRelease::NotReferenced;
        }
        self.stack_references -= 1;
        if self.stack_references == 0 {
            StackReferenceRelease::Unreferenced(SubItems::collect(&self.items))
        } else {
            StackReferenceRelease::StillReferenced
        }
    }

    /// Takes a snapshot of the sub items (C# `SubItems`).
    pub(crate) fn sub_items(&self) -> SubItems {
        SubItems::collect(&self.items)
    }

    /// One-lock snapshot of the fields the `Debug` renderer prints, as
    /// `(items, stack_references, is_read_only)`.
    pub(crate) fn debug_snapshot(&self) -> (Vec<StackItem>, isize, bool) {
        (self.items.clone(), self.stack_references, self.is_read_only)
    }
}

thread_local! {
    static DROP_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DROP_QUEUE: std::cell::RefCell<Vec<StackItem>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

struct DropQueueResetGuard;

impl Drop for DropQueueResetGuard {
    fn drop(&mut self) {
        let leftover = DROP_QUEUE
            .try_with(|q| std::mem::take(&mut *q.borrow_mut()))
            .unwrap_or_default();
        let _ = DROP_ACTIVE.try_with(|a| a.set(false));
        drop(leftover);
    }
}

/// Drops compound child items iteratively using a thread-local work queue so
/// deeply nested `Array`/`Struct`/`Map` graphs never overflow the native call
/// stack on drop.
pub(crate) fn drop_compound_children(items: Vec<StackItem>) {
    let Ok(already_active) = DROP_ACTIVE.try_with(std::cell::Cell::get) else {
        return;
    };

    if already_active {
        let _ = DROP_QUEUE.try_with(|q| {
            q.borrow_mut()
                .extend(items.into_iter().filter(StackItem::may_contain_compounds));
        });
        return;
    }

    if DROP_ACTIVE.try_with(|a| a.set(true)).is_err() {
        return;
    }
    let _guard = DropQueueResetGuard;

    let mut local = items;
    loop {
        while let Some(item) = local.pop() {
            drop(item);
        }
        let swapped = DROP_QUEUE.try_with(|q| {
            let mut queue = q.borrow_mut();
            if queue.is_empty() {
                false
            } else {
                std::mem::swap(&mut local, &mut *queue);
                true
            }
        });
        if !matches!(swapped, Ok(true)) {
            break;
        }
    }
}

impl Drop for CompoundInner {
    fn drop(&mut self) {
        if self.items.iter().any(StackItem::may_contain_compounds) {
            drop_compound_children(std::mem::take(&mut self.items));
        }
    }
}

/// The state behind one compound stack item, as its wrapper holds it.
///
/// The wrapper only supplies the diagnostics of its item type. Every operation
/// takes the lock here, so the rule that displaced items are dropped only after
/// the lock is released (dropping a compound item may take other locks) holds
/// for both wrappers without being restated in either.
#[derive(Debug, Clone)]
pub(crate) struct Compound {
    inner: Arc<Mutex<CompoundInner>>,
    id: usize,
}

impl Compound {
    /// Creates the state for a new compound value with the specified items.
    pub(crate) fn new(items: Vec<StackItem>, read_only: &'static str, empty: &'static str) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CompoundInner::new(items, read_only, empty))),
            id: next_stack_item_id(),
        }
    }

    /// Returns the unique identifier for this value (used for reference equality).
    #[inline]
    pub(crate) const fn id(&self) -> usize {
        self.id
    }

    /// Returns the number of stack references held on this value.
    pub(crate) fn stack_references(&self) -> isize {
        self.inner.lock().stack_references
    }

    /// Returns whether this value is stack referenced (C# `IsStackReferenced`).
    pub(crate) fn is_stack_referenced(&self) -> bool {
        self.inner.lock().stack_references != 0
    }

    pub(crate) fn add_stack_references(&self, count: usize) -> Option<SubItems> {
        self.inner.lock().add_stack_references(count)
    }

    pub(crate) fn increment_stack_references(&self, count: usize) {
        self.inner.lock().inc_stack_references(count);
    }

    pub(crate) fn decrement_stack_references(&self, count: usize) {
        self.inner.lock().dec_stack_references(count);
    }

    pub(crate) fn remove_stack_reference(&self) -> StackReferenceRelease {
        self.inner.lock().remove_stack_reference()
    }

    /// Takes a snapshot of the sub items (C# `SubItems`).
    pub(crate) fn sub_items(&self) -> SubItems {
        self.inner.lock().sub_items()
    }

    /// Returns whether the value is marked as read-only.
    pub(crate) fn is_read_only(&self) -> bool {
        self.inner.lock().is_read_only
    }

    pub(crate) fn set_read_only(&self, read_only: bool) {
        self.inner.lock().is_read_only = read_only;
    }

    /// Gets a snapshot of the items.
    pub(crate) fn items(&self) -> Vec<StackItem> {
        self.inner.lock().items.clone()
    }

    /// Moves the backing items vector out without cloning when uniquely owned,
    /// falling back to cloning when shared.
    pub(crate) fn into_items(self) -> Vec<StackItem> {
        match Arc::try_unwrap(self.inner) {
            Ok(mutex) => std::mem::take(&mut mutex.into_inner().items),
            Err(arc) => arc.lock().items.clone(),
        }
    }

    /// Returns a stable pointer used for identity tracking.
    pub(crate) fn as_ptr(&self) -> *const StackItem {
        self.inner.lock().items.as_ptr()
    }

    /// Gets the item at the specified index.
    pub(crate) fn get(&self, index: usize) -> Option<StackItem> {
        self.inner.lock().get(index)
    }

    /// Sets the item at the specified index.
    pub(crate) fn set(&self, index: usize, item: StackItem) -> VmResult<()> {
        let replaced = self.inner.lock().set(index, item)?;
        drop(replaced);
        Ok(())
    }

    /// Adds an item to the end of the value.
    pub(crate) fn push(&self, item: StackItem) -> VmResult<()> {
        self.inner.lock().push(item)
    }

    /// Removes and returns the last item in the value.
    pub(crate) fn pop(&self) -> VmResult<StackItem> {
        self.inner.lock().pop()
    }

    /// Inserts an item at the specified index.
    pub(crate) fn insert(&self, index: usize, item: StackItem) -> VmResult<()> {
        self.inner.lock().insert(index, item)
    }

    /// Removes the item at the specified index.
    pub(crate) fn remove(&self, index: usize) -> VmResult<StackItem> {
        self.inner.lock().remove(index)
    }

    /// Gets the number of items in the value.
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().items.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inner.lock().items.is_empty()
    }

    /// Removes all items from the value.
    pub(crate) fn clear(&self) -> VmResult<()> {
        let removed = self.inner.lock().clear()?;
        drop(removed);
        Ok(())
    }

    /// Reverses the order of the items.
    pub(crate) fn reverse(&self) -> VmResult<()> {
        self.inner.lock().reverse()
    }

    /// Provides zero-copy read access to the items under the lock.
    #[inline]
    pub(crate) fn with_items<R>(&self, f: impl FnOnce(&[StackItem]) -> R) -> R {
        let inner = self.inner.lock();
        f(&inner.items)
    }

    /// Provides zero-copy mutable access to the items under the lock.
    #[inline]
    pub(crate) fn with_items_mut<R>(&self, f: impl FnOnce(&mut Vec<StackItem>) -> R) -> R {
        let mut inner = self.inner.lock();
        f(&mut inner.items)
    }

    /// One-lock snapshot of the fields the `Debug` renderer prints, as
    /// `(items, id, stack_references, is_read_only)`.
    pub(crate) fn debug_snapshot(&self) -> (Vec<StackItem>, usize, isize, bool) {
        let (items, stack_references, is_read_only) = self.inner.lock().debug_snapshot();
        (items, self.id, stack_references, is_read_only)
    }

    /// Returns a weak handle to the shared compound interior for cycle-breaking
    /// on engine teardown.
    pub(crate) fn downgrade(&self) -> std::sync::Weak<Mutex<CompoundInner>> {
        Arc::downgrade(&self.inner)
    }

    pub(crate) fn mark_tracked_for_engine(&self, engine_id: u64) -> bool {
        let mut inner = self.inner.lock();
        if inner.tracked_engine_id == engine_id {
            false
        } else {
            inner.tracked_engine_id = engine_id;
            true
        }
    }
}

/// The error reported when an index falls outside the value.
fn index_out_of_range(index: usize) -> VmError {
    VmError::invalid_operation_msg(format!("Index out of range: {index}"))
}

/// Generates the wrapper surface shared by [`Array`](super::Array) and
/// [`Struct`](super::Struct) around the single [`Compound`] implementation.
///
/// The two wrappers differ only in their type tag, their diagnostics, and the
/// noun their documentation uses; the delegation is generated once here so it
/// cannot drift between the types. Type-specific behaviour (the `get` result
/// shape, `Array::insert`, `Struct::clone_with_limits`, the `Array` iterators)
/// stays in the wrapper modules next to the wrapper struct.
macro_rules! compound_wrapper {
    (
        $(#[$meta:meta])*
        $name:ident, $doc_kind:literal, read_only: $read_only:expr, empty: $empty:expr $(,)?
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone)]
        pub struct $name {
            state: Compound,
        }

        impl $name {
            #[doc = concat!("Creates a new ", $doc_kind, " with the specified items.")]
            ///
            /// As in neo-vm v3.10.1, a compound holds no reference counter and
            /// none of its methods touch one: the opcode handlers do the counting.
            #[must_use]
            pub fn new(items: Vec<StackItem>) -> Self {
                Self {
                    state: Compound::new(items, $read_only, $empty),
                }
            }

            #[doc = concat!(
                "Returns the number of stack references held on this ",
                $doc_kind,
                "."
            )]
            #[must_use]
            pub fn stack_references(&self) -> isize {
                self.state.stack_references()
            }

            #[doc = concat!(
                "Returns whether this ",
                $doc_kind,
                " is stack referenced (C# `IsStackReferenced`)."
            )]
            #[must_use]
            pub fn is_stack_referenced(&self) -> bool {
                self.state.is_stack_referenced()
            }

            #[doc = concat!(
                "Adds `count` stack references. Returns the sub items when this call",
                " made the ",
                $doc_kind,
                " stack referenced."
            )]
            pub(crate) fn add_stack_references(&self, count: usize) -> Option<SubItems> {
                self.state.add_stack_references(count)
            }

            /// Adds `count` stack references without touching any sub item
            /// (C# `CompoundType.StackReferences++`).
            pub(crate) fn increment_stack_references(&self, count: usize) {
                self.state.increment_stack_references(count);
            }

            /// Removes `count` stack references without touching any sub item
            /// (C# `CompoundType.StackReferences--`).
            pub(crate) fn decrement_stack_references(&self, count: usize) {
                self.state.decrement_stack_references(count);
            }

            #[doc = concat!(
                "Removes one stack reference, if the ",
                $doc_kind,
                " is stack referenced."
            )]
            pub(crate) fn remove_stack_reference(&self) -> StackReferenceRelease {
                self.state.remove_stack_reference()
            }

            /// Takes a snapshot of the sub items (C# `SubItems`).
            pub(crate) fn sub_items(&self) -> SubItems {
                self.state.sub_items()
            }

            #[doc = concat!(
                "Returns the unique identifier for this ",
                $doc_kind,
                " (used for reference equality)."
            )]
            #[inline]
            #[must_use]
            pub const fn id(&self) -> usize {
                self.state.id()
            }

            /// Returns whether the compound is marked as read-only.
            #[must_use]
            pub fn is_read_only(&self) -> bool {
                self.state.is_read_only()
            }

            #[doc = concat!("Sets the read-only state of the ", $doc_kind, ".")]
            pub fn set_read_only(&self, read_only: bool) {
                self.state.set_read_only(read_only);
            }

            #[doc = concat!("Gets the items in the ", $doc_kind, ".")]
            #[must_use]
            pub fn items(&self) -> Vec<StackItem> {
                self.state.items()
            }

            #[doc = concat!("Takes the items in the ", $doc_kind, " without cloning when uniquely owned.")]
            #[must_use]
            pub fn into_items(self) -> Vec<StackItem> {
                self.state.into_items()
            }

            /// Returns a stable pointer used for identity tracking.
            #[must_use]
            pub fn as_ptr(&self) -> *const StackItem {
                self.state.as_ptr()
            }

            /// Sets the item at the specified index.
            pub fn set(&self, index: usize, item: StackItem) -> VmResult<()> {
                self.state.set(index, item)
            }

            #[doc = concat!("Adds an item to the end of the ", $doc_kind, ".")]
            pub fn push(&self, item: StackItem) -> VmResult<()> {
                self.state.push(item)
            }

            #[doc = concat!("Removes and returns the last item in the ", $doc_kind, ".")]
            pub fn pop(&self) -> VmResult<StackItem> {
                self.state.pop()
            }

            /// Removes the item at the specified index.
            pub fn remove(&self, index: usize) -> VmResult<StackItem> {
                self.state.remove(index)
            }

            #[doc = concat!("Gets the number of items in the ", $doc_kind, ".")]
            #[must_use]
            pub fn len(&self) -> usize {
                self.state.len()
            }

            #[doc = concat!("Returns true if the ", $doc_kind, " is empty.")]
            #[must_use]
            pub fn is_empty(&self) -> bool {
                self.state.is_empty()
            }

            #[doc = concat!("Removes all items from the ", $doc_kind, ".")]
            pub fn clear(&self) -> VmResult<()> {
                self.state.clear()
            }

            #[doc = concat!("Creates a deep copy of the ", $doc_kind, ".")]
            pub fn deep_copy(&self) -> VmResult<Self> {
                match StackItem::$name(self.clone()).deep_clone_with_read_only(true) {
                    StackItem::$name(copy) => Ok(copy),
                    _ => unreachable!("deep_clone_with_read_only preserves compound kind"),
                }
            }

            /// Gets the type of the stack item.
            #[must_use]
            pub const fn stack_item_type(&self) -> StackItemType {
                StackItemType::$name
            }

            /// Returns an iterator over the items.
            #[must_use]
            pub fn iter(&self) -> std::vec::IntoIter<StackItem> {
                self.items().into_iter()
            }

            /// Provides zero-copy read access to the items under the lock.
            ///
            /// This avoids the `Vec` clone that `items()` performs, which is
            /// significant when the caller only needs to inspect or iterate
            /// without taking ownership.
            #[inline]
            pub fn with_items<R>(&self, f: impl FnOnce(&[StackItem]) -> R) -> R {
                self.state.with_items(f)
            }

            /// Provides zero-copy mutable access to the items under the lock.
            #[inline]
            pub fn with_items_mut<R>(&self, f: impl FnOnce(&mut Vec<StackItem>) -> R) -> R {
                self.state.with_items_mut(f)
            }

            #[doc = concat!("Reverses the order of items in the ", $doc_kind, ".")]
            pub fn reverse_items(&self) -> VmResult<()> {
                self.state.reverse()
            }

            /// One-lock snapshot of the fields the `Debug` renderer prints, as
            /// `(items, id, stack_references, is_read_only)`.
            pub(crate) fn debug_snapshot(&self) -> (Vec<StackItem>, usize, isize, bool) {
                self.state.debug_snapshot()
            }

            /// Returns a weak handle to the shared compound interior for
            /// cycle-breaking on engine teardown.
            pub(crate) fn downgrade(
                &self,
            ) -> std::sync::Weak<parking_lot::Mutex<crate::stack_item::compound::CompoundInner>>
            {
                self.state.downgrade()
            }

            pub(crate) fn mark_tracked_for_engine(&self, engine_id: u64) -> bool {
                self.state.mark_tracked_for_engine(engine_id)
            }
        }

        impl From<$name> for Vec<StackItem> {
            fn from(compound: $name) -> Self {
                compound.items()
            }
        }

        impl IntoIterator for $name {
            type Item = StackItem;
            type IntoIter = std::vec::IntoIter<StackItem>;

            fn into_iter(self) -> Self::IntoIter {
                self.items().into_iter()
            }
        }

        impl IntoIterator for &$name {
            type Item = StackItem;
            type IntoIter = std::vec::IntoIter<StackItem>;

            fn into_iter(self) -> Self::IntoIter {
                self.iter()
            }
        }
    };
}
pub(crate) use compound_wrapper;
