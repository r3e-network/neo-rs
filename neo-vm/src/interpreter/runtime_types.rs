use crate::StackValue as AbiStackValue;
use crate::tree_convert::{Compound, Step, TreeWalk, map_entries, rebuild_tree};
use alloc::{string::String, vec, vec::Vec};
use core::fmt;

mod abi;
mod counted;
mod propagate;
#[cfg(test)]
mod tests;

pub(crate) use abi::{
    discard_abi_values, ensure_abi_nesting, into_abi_value, to_abi_stack, to_abi_value,
};
pub(crate) use counted::counted_items;
pub(crate) use propagate::{
    compound_id, contains_compound_id, propagate_aliases_from_sources, propagate_update,
};

/// Deepest compound nesting the lightweight interpreter lets a value reach.
///
/// A primitive nests zero levels; an Array, Struct or Map nests one level more
/// than its deepest child. This used to be a limit of its own because clone,
/// drop, debug, equality and the ABI conversions descended one native frame set
/// per level. Every one of those walks now runs on an explicit stack, so the
/// only bound left is the canonical engine's own: a value that nests `n` levels
/// deep needs at least `n` items, and `MaxStackSize` caps those at
/// `MAX_STACK_SIZE`.
///
/// Keeping the two equal is what removes the old consensus divergence where a
/// script that nested 65 to 2048 levels faulted here and halted in the
/// canonical engine.
pub const MAX_COMPOUND_NESTING_DEPTH: usize = super::state::MAX_STACK_SIZE;

/// The fault for a value that would nest deeper than
/// [`MAX_COMPOUND_NESTING_DEPTH`].
///
/// A host call that fails with this message faults the execution even inside
/// a TRY block, the same as a host call that hands back such a value.
pub const NESTING_DEPTH_ERROR: &str = "compound nesting depth exceeds maximum";
pub(crate) const ITEM_COUNT_ERROR: &str = "item count exceeds maximum stack size";

pub(crate) enum StackValue {
    Integer(i64),
    BigInteger(Vec<u8>),
    ByteString(Vec<u8>),
    Boolean(bool),
    Pointer(usize),
    Array(u64, Vec<StackValue>),
    Struct(u64, Vec<StackValue>),
    Map(u64, Vec<(StackValue, StackValue)>),
    Buffer(u64, Vec<u8>),
    Interop(u64),
    Iterator(u64),
    Null,
}

pub(crate) const MAX_MATERIALIZED_NODES: usize = super::state::MAX_STACK_SIZE * 64;
pub(crate) use counted::MAX_MATERIALIZED_BYTES;

impl StackValue {
    /// Returns whether this value is a compound collection (`Array`, `Struct`, or `Map`).
    #[inline]
    pub(crate) fn is_compound(&self) -> bool {
        matches!(self, Self::Array(..) | Self::Struct(..) | Self::Map(..))
    }

    /// Clones this value after verifying in O(unique nodes) time that its
    /// materialized tree stays within the node and byte budgets.
    #[inline]
    pub(crate) fn try_clone_bounded(&self) -> Result<Self, String> {
        if self.is_compound()
            && counted::roots_exceed_budget(
                [core::slice::from_ref(self)],
                MAX_MATERIALIZED_NODES,
                MAX_MATERIALIZED_BYTES,
            )
        {
            return Err(ITEM_COUNT_ERROR.to_string());
        }
        Ok(self.clone())
    }

    /// Moves the children of `self` out, leaving an empty compound behind.
    ///
    /// Only used by [`Drop`] and by the walkers that consume a value in place,
    /// both of which then hold the children on an explicit stack instead of
    /// letting the drop glue recurse.
    fn take_children(&mut self) -> Vec<StackValue> {
        match self {
            StackValue::Array(_, items) | StackValue::Struct(_, items) => core::mem::take(items),
            StackValue::Map(_, entries) => {
                let entries = core::mem::take(entries);
                let mut flat = Vec::with_capacity(entries.len().saturating_mul(2));
                for (key, value) in entries {
                    flat.push(key);
                    flat.push(value);
                }
                flat
            }
            StackValue::Buffer(_, _)
            | StackValue::Integer(_)
            | StackValue::BigInteger(_)
            | StackValue::ByteString(_)
            | StackValue::Boolean(_)
            | StackValue::Pointer(_)
            | StackValue::Interop(_)
            | StackValue::Iterator(_)
            | StackValue::Null => Vec::new(),
        }
    }
}

/// Frees a value without recursing on its nesting depth.
///
/// A value nesting `MaxStackSize` levels deep is legal, and the drop glue the
/// compiler derives descends one native frame set per level. Children are moved
/// onto an explicit work list here, so only two frames are ever live.
impl Drop for StackValue {
    fn drop(&mut self) {
        release_values(self.take_children());
    }
}

/// Copies a value without recursing on its nesting depth.
impl Clone for StackValue {
    fn clone(&self) -> Self {
        copy_value(self, None)
    }
}

/// Compares two values without recursing on their nesting depth.
impl PartialEq for StackValue {
    fn eq(&self, other: &Self) -> bool {
        let mut pending: Vec<(&StackValue, &StackValue)> = vec![(self, other)];
        while let Some((left, right)) = pending.pop() {
            match (left, right) {
                (StackValue::Integer(left), StackValue::Integer(right)) => {
                    if left != right {
                        return false;
                    }
                }
                (StackValue::BigInteger(left), StackValue::BigInteger(right)) => {
                    if left != right {
                        return false;
                    }
                }
                (StackValue::ByteString(left), StackValue::ByteString(right)) => {
                    if left != right {
                        return false;
                    }
                }
                (StackValue::Boolean(left), StackValue::Boolean(right)) => {
                    if left != right {
                        return false;
                    }
                }
                (StackValue::Pointer(left), StackValue::Pointer(right)) => {
                    if left != right {
                        return false;
                    }
                }
                (StackValue::Buffer(left, _), StackValue::Buffer(right, _)) => {
                    if left != right {
                        return false;
                    }
                }
                (StackValue::Interop(left), StackValue::Interop(right)) => {
                    if left != right {
                        return false;
                    }
                }
                (StackValue::Iterator(left), StackValue::Iterator(right)) => {
                    if left != right {
                        return false;
                    }
                }
                (StackValue::Null, StackValue::Null) => {}
                (StackValue::Array(left, left_items), StackValue::Array(right, right_items))
                | (StackValue::Struct(left, left_items), StackValue::Struct(right, right_items)) => {
                    if left != right || left_items.len() != right_items.len() {
                        return false;
                    }
                    pending.extend(left_items.iter().zip(right_items.iter()));
                }
                (StackValue::Map(left, left_items), StackValue::Map(right, right_items)) => {
                    if left != right || left_items.len() != right_items.len() {
                        return false;
                    }
                    for ((left_key, left_value), (right_key, right_value)) in
                        left_items.iter().zip(right_items.iter())
                    {
                        pending.push((left_value, right_value));
                        pending.push((left_key, right_key));
                    }
                }
                _ => return false,
            }
        }
        true
    }
}

/// Formats a value without recursing on its nesting depth.
impl fmt::Debug for StackValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut steps = vec![DebugStep::Enter(self)];
        while let Some(step) = steps.pop() {
            match step {
                DebugStep::Text(text) => f.write_str(text)?,
                DebugStep::Separator => f.write_str(", ")?,
                DebugStep::Enter(value) => match value {
                    StackValue::Integer(value) => write!(f, "Integer({value})")?,
                    StackValue::BigInteger(bytes) => write!(f, "BigInteger({bytes:?})")?,
                    StackValue::ByteString(bytes) => write!(f, "ByteString({bytes:?})")?,
                    StackValue::Boolean(value) => write!(f, "Boolean({value})")?,
                    StackValue::Pointer(value) => write!(f, "Pointer({value})")?,
                    StackValue::Buffer(id, bytes) => write!(f, "Buffer({id}, {bytes:?})")?,
                    StackValue::Interop(handle) => write!(f, "Interop({handle})")?,
                    StackValue::Iterator(handle) => write!(f, "Iterator({handle})")?,
                    StackValue::Null => f.write_str("Null")?,
                    StackValue::Array(id, items) => {
                        write!(f, "Array({id}, ")?;
                        steps.push(DebugStep::Text("])"));
                        push_debug_list(&mut steps, items);
                    }
                    StackValue::Struct(id, items) => {
                        write!(f, "Struct({id}, ")?;
                        steps.push(DebugStep::Text("])"));
                        push_debug_list(&mut steps, items);
                    }
                    StackValue::Map(id, entries) => {
                        write!(f, "Map({id}, [")?;
                        steps.push(DebugStep::Text("])"));
                        for (index, (key, value)) in entries.iter().enumerate().rev() {
                            steps.push(DebugStep::Enter(value));
                            steps.push(DebugStep::Text(", "));
                            steps.push(DebugStep::Enter(key));
                            steps.push(DebugStep::Text("("));
                            if index > 0 {
                                steps.push(DebugStep::Separator);
                            }
                        }
                    }
                },
            }
        }
        Ok(())
    }
}

/// Queues `[a, b, c]` for the debug walker, separators included.
fn push_debug_list<'a>(steps: &mut Vec<DebugStep<'a>>, items: &'a [StackValue]) {
    for (index, item) in items.iter().enumerate().rev() {
        steps.push(DebugStep::Enter(item));
        if index > 0 {
            steps.push(DebugStep::Separator);
        }
    }
    steps.push(DebugStep::Text("["));
}

#[derive(Clone, Copy)]
enum DebugStep<'a> {
    Enter(&'a StackValue),
    Text(&'static str),
    Separator,
}

impl crate::runtime::PendingExceptionValue for StackValue {
    fn from_exception_message(message: alloc::string::String) -> Self {
        Self::ByteString(message.into_bytes())
    }
}

/// Drops `values` without recursing on their nesting depth.
pub(crate) fn release_values(values: Vec<StackValue>) {
    let mut pending = values;
    while let Some(mut value) = pending.pop() {
        let children = value.take_children();
        pending.extend(children);
    }
}

/// Disposes of interpreter values that the execution no longer needs.
#[inline]
pub(crate) fn discard_values(values: Vec<StackValue>) {
    if cfg!(target_arch = "riscv32") {
        // The PolkaVM/riscv32 guest allocator is reset per execution, so the
        // guest skips walking and freeing state it is about to abandon.
        core::mem::forget(values);
    } else {
        // Hosts keep running after the execution, so the memory has to be
        // returned. Compound values can nest arbitrarily deep; release them
        // without a recursive drop.
        release_values(values);
    }
}

/// Returns whether `value` nests more than `limit` compound levels.
///
/// Runs on an explicit stack with O(unique nodes) compound-depth memoization,
/// so both deep linear chains and exponential DAGs stay bounded.
pub(crate) fn nesting_exceeds(value: &StackValue, limit: usize) -> bool {
    if !value.is_compound() {
        return false;
    }
    if limit == 0 {
        return true;
    }

    enum Children<'a> {
        Items(&'a [StackValue]),
        Entries(&'a [(StackValue, StackValue)], bool),
    }

    struct Frame<'a> {
        id: u64,
        depth: usize,
        children: Children<'a>,
        max_child: usize,
    }

    fn open_frame<'a>(node: &'a StackValue) -> Option<(u64, Children<'a>)> {
        match node {
            StackValue::Array(id, items) | StackValue::Struct(id, items) => {
                Some((*id, Children::Items(items)))
            }
            StackValue::Map(id, entries) => Some((*id, Children::Entries(entries, false))),
            _ => None,
        }
    }

    let Some((root_id, root_children)) = open_frame(value) else {
        return false;
    };
    let mut memo: alloc::collections::BTreeMap<u64, usize> = alloc::collections::BTreeMap::new();
    let mut frames = vec![Frame {
        id: root_id,
        depth: 0,
        children: root_children,
        max_child: 0,
    }];

    while let Some(frame) = frames.last_mut() {
        let next_child: Option<&StackValue> = match &mut frame.children {
            Children::Items(slice) => match slice.split_first() {
                Some((head, tail)) => {
                    *slice = tail;
                    Some(head)
                }
                None => None,
            },
            Children::Entries(slice, second) => {
                if let Some(((k, v), tail)) = slice.split_first() {
                    if *second {
                        *slice = tail;
                        *second = false;
                        Some(v)
                    } else {
                        *second = true;
                        Some(k)
                    }
                } else {
                    None
                }
            }
        };

        if let Some(child) = next_child {
            let child_depth = frame.depth + 1;
            if child.is_compound() {
                if child_depth >= limit {
                    return true;
                }
                if let Some((cid, cchildren)) = open_frame(child) {
                    if let Some(&sub_height) = memo.get(&cid) {
                        if child_depth + sub_height > limit {
                            return true;
                        }
                        frame.max_child = frame.max_child.max(sub_height);
                    } else {
                        frames.push(Frame {
                            id: cid,
                            depth: child_depth,
                            children: cchildren,
                            max_child: 0,
                        });
                    }
                }
            }
        } else {
            let finished = frames.pop().expect("frame present");
            let height = 1 + finished.max_child;
            memo.insert(finished.id, height);
            if let Some(parent) = frames.last_mut() {
                parent.max_child = parent.max_child.max(height);
            } else if height > limit {
                return true;
            }
        }
    }
    false
}

/// Rejects `value` unless it can become the child of a compound value.
pub(crate) fn ensure_nestable(value: &StackValue) -> Result<(), String> {
    if nesting_exceeds(value, MAX_COMPOUND_NESTING_DEPTH - 1) {
        return Err(NESTING_DEPTH_ERROR.to_string());
    }
    Ok(())
}

/// Copies `value` without recursing on its nesting depth.
///
/// With an allocator the compound copies and buffers get fresh identities (a
/// deep clone); without it they keep the identities of the originals (a plain
/// clone, which shares nothing but is compared by identity).
fn copy_value(value: &StackValue, ids: Option<&mut CompoundIds>) -> StackValue {
    /// Copies one value; a compound gets its identity before its children are
    /// copied.
    struct Copier<'a> {
        ids: Option<&'a mut CompoundIds>,
    }

    impl<'a> TreeWalk<&'a StackValue, StackValue, (Compound, u64)> for Copier<'a> {
        type Error = std::convert::Infallible;

        fn enter(
            &mut self,
            value: &'a StackValue,
        ) -> Result<Step<&'a StackValue, StackValue, (Compound, u64)>, std::convert::Infallible>
        {
            Ok(match value {
                StackValue::Integer(value) => Step::Leaf(StackValue::Integer(*value)),
                StackValue::BigInteger(bytes) => Step::Leaf(StackValue::BigInteger(bytes.clone())),
                StackValue::ByteString(bytes) => Step::Leaf(StackValue::ByteString(bytes.clone())),
                StackValue::Boolean(value) => Step::Leaf(StackValue::Boolean(*value)),
                StackValue::Pointer(value) => Step::Leaf(StackValue::Pointer(*value)),
                StackValue::Buffer(id, bytes) => {
                    Step::Leaf(StackValue::Buffer(self.fresh_id(*id), bytes.clone()))
                }
                StackValue::Interop(handle) => Step::Leaf(StackValue::Interop(*handle)),
                StackValue::Iterator(handle) => Step::Leaf(StackValue::Iterator(*handle)),
                StackValue::Null => Step::Leaf(StackValue::Null),
                StackValue::Array(id, items) => Step::Compound(
                    (Compound::Array, self.fresh_id(*id)),
                    items.iter().collect(),
                ),
                StackValue::Struct(id, items) => Step::Compound(
                    (Compound::Struct, self.fresh_id(*id)),
                    items.iter().collect(),
                ),
                StackValue::Map(id, entries) => Step::Compound(
                    (Compound::Map, self.fresh_id(*id)),
                    entries
                        .iter()
                        .flat_map(|(key, value)| [key, value])
                        .collect(),
                ),
            })
        }

        fn close(&mut self, kind: (Compound, u64), children: Vec<StackValue>) -> StackValue {
            match kind {
                (Compound::Array, id) => StackValue::Array(id, children),
                (Compound::Struct, id) => StackValue::Struct(id, children),
                (Compound::Map, id) => StackValue::Map(id, map_entries(children)),
            }
        }
    }

    impl Copier<'_> {
        /// The identity of the copy of the compound or buffer `id`: a fresh one
        /// from the allocator, else `id`.
        fn fresh_id(&mut self, id: u64) -> u64 {
            self.ids.as_deref_mut().map_or(id, CompoundIds::alloc)
        }
    }

    rebuild_tree(value, &mut Copier { ids })
}

#[derive(Default)]
pub(crate) struct CompoundIds {
    next: u64,
}

impl CompoundIds {
    fn alloc(&mut self) -> u64 {
        let id = self.next;
        self.next += 1;
        id
    }

    /// Clones a value that APPEND or SETITEM stores into a collection,
    /// enforcing C# `Struct.Clone` stack/item bounds.
    pub(crate) fn clone_for_mutation(&mut self, value: &StackValue) -> Result<StackValue, String> {
        self.clone_struct_for_storage(value)
    }

    pub(crate) fn array(&mut self, items: Vec<StackValue>) -> StackValue {
        StackValue::Array(self.alloc(), items)
    }

    pub(crate) fn r#struct(&mut self, items: Vec<StackValue>) -> StackValue {
        StackValue::Struct(self.alloc(), items)
    }

    pub(crate) fn map(&mut self, items: Vec<(StackValue, StackValue)>) -> StackValue {
        StackValue::Map(self.alloc(), items)
    }

    /// Clones a value for storage by APPEND, SETITEM or VALUES: a struct is
    /// copied up to the stack/materialization limit, everything else is shared.
    pub(crate) fn clone_struct_for_storage(
        &mut self,
        value: &StackValue,
    ) -> Result<StackValue, String> {
        struct BoundedStructClone<'a> {
            ids: &'a mut CompoundIds,
            remaining: usize,
        }

        impl<'a> TreeWalk<&'a StackValue, StackValue, u64> for BoundedStructClone<'a> {
            type Error = String;

            fn enter(
                &mut self,
                value: &'a StackValue,
            ) -> Result<Step<&'a StackValue, StackValue, u64>, String> {
                if self.remaining == 0 {
                    return Err(ITEM_COUNT_ERROR.to_string());
                }
                self.remaining -= 1;
                match value {
                    StackValue::Struct(_, items) => {
                        Ok(Step::Compound(self.ids.alloc(), items.iter().collect()))
                    }
                    shared => Ok(Step::Leaf(shared.try_clone_bounded()?)),
                }
            }

            fn close(&mut self, id: u64, children: Vec<StackValue>) -> StackValue {
                StackValue::Struct(id, children)
            }
        }

        crate::tree_convert::convert_tree(
            value,
            &mut BoundedStructClone {
                ids: self,
                remaining: super::state::MAX_STACK_SIZE,
            },
        )
    }

    pub(crate) fn deep_clone(&mut self, value: &StackValue) -> StackValue {
        copy_value(value, Some(self))
    }

    /// Imports a value that crossed the host boundary.
    pub(crate) fn import_abi(&mut self, value: AbiStackValue) -> StackValue {
        rebuild_tree(value, self)
    }
}

/// The walk behind `import_abi`: every compound and buffer of the imported
/// value gets a fresh identity.
impl TreeWalk<AbiStackValue, StackValue, Compound> for CompoundIds {
    type Error = std::convert::Infallible;

    fn enter(
        &mut self,
        value: AbiStackValue,
    ) -> Result<Step<AbiStackValue, StackValue, Compound>, std::convert::Infallible> {
        Ok(match value {
            AbiStackValue::Integer(value) => Step::Leaf(StackValue::Integer(value)),
            AbiStackValue::BigInteger(bytes) => Step::Leaf(StackValue::BigInteger(bytes)),
            AbiStackValue::ByteString(bytes) => Step::Leaf(StackValue::ByteString(bytes)),
            AbiStackValue::Boolean(value) => Step::Leaf(StackValue::Boolean(value)),
            AbiStackValue::Pointer(value) => Step::Leaf(StackValue::Pointer(value as usize)),
            AbiStackValue::Buffer(bytes) => Step::Leaf(StackValue::Buffer(self.alloc(), bytes)),
            AbiStackValue::Interop(handle) => Step::Leaf(StackValue::Interop(handle)),
            AbiStackValue::Iterator(handle) => Step::Leaf(StackValue::Iterator(handle)),
            AbiStackValue::Null => Step::Leaf(StackValue::Null),
            AbiStackValue::Array(items) => Step::Compound(Compound::Array, items),
            AbiStackValue::Struct(items) => Step::Compound(Compound::Struct, items),
            AbiStackValue::Map(entries) => Step::Compound(
                Compound::Map,
                entries
                    .into_iter()
                    .flat_map(|(key, value)| [key, value])
                    .collect(),
            ),
        })
    }

    fn close(&mut self, kind: Compound, children: Vec<StackValue>) -> StackValue {
        match kind {
            Compound::Array => self.array(children),
            Compound::Struct => self.r#struct(children),
            Compound::Map => self.map(map_entries(children)),
        }
    }
}

pub(crate) fn structurally_equal(left: &StackValue, right: &StackValue) -> bool {
    let mut pending: Vec<(&StackValue, &StackValue)> = vec![(left, right)];
    while let Some((left, right)) = pending.pop() {
        match (left, right) {
            (StackValue::Integer(left), StackValue::Integer(right)) if left == right => {}
            (StackValue::BigInteger(left), StackValue::BigInteger(right)) if left == right => {}
            (StackValue::ByteString(left), StackValue::ByteString(right)) if left == right => {}
            (StackValue::Boolean(left), StackValue::Boolean(right)) if left == right => {}
            (StackValue::Pointer(left), StackValue::Pointer(right)) if left == right => {}
            (StackValue::Interop(left), StackValue::Interop(right)) if left == right => {}
            (StackValue::Iterator(left), StackValue::Iterator(right)) if left == right => {}
            (StackValue::Buffer(_, left), StackValue::Buffer(_, right)) if left == right => {}
            (StackValue::Null, StackValue::Null) => {}
            (StackValue::Array(_, left), StackValue::Array(_, right))
            | (StackValue::Struct(_, left), StackValue::Struct(_, right)) => {
                if left.len() != right.len() {
                    return false;
                }
                pending.extend(left.iter().zip(right.iter()));
            }
            (StackValue::Map(_, left), StackValue::Map(_, right)) => {
                if left.len() != right.len() {
                    return false;
                }
                pending.extend(left.iter().zip(right).flat_map(
                    |((left_key, left_value), (right_key, right_value))| {
                        [(left_value, right_value), (left_key, right_key)]
                    },
                ));
            }
            _ => return false,
        }
    }
    true
}
