//! Struct stack item implementation for the Neo Virtual Machine.
//!
//! This module provides the Struct stack item implementation used in the Neo VM.

use crate::ExecutionEngineLimits;
use crate::StackItemType;
use crate::error::{VmError, VmResult};
use crate::reference_counter::{StackReferenceRelease, SubItems};
use crate::stack_item::StackItem;
use crate::stack_item::compound::Compound;
use std::collections::HashSet;

use super::compound::compound_wrapper;

/// Diagnostic reported when a struct is mutated after being frozen.
const READ_ONLY: &str = "The struct is readonly, can not modify.";
/// Diagnostic reported when an item is popped from an empty struct.
const EMPTY: &str = "Struct is empty";
/// Diagnostic reported when a limited clone exceeds the clone budget or meets a struct twice.
const CLONE_LIMIT_EXCEEDED: &str = "Beyond struct subitem clone limits!";

compound_wrapper!(
    /// Represents a struct of stack items in the VM.
    ///
    /// The state and its locking live in [`Compound`]; this wrapper only adds the
    /// struct's type tag and diagnostics.
    Struct,
    "struct",
    read_only: READ_ONLY,
    empty: EMPTY,
);

impl Struct {
    /// Gets the item at the specified index.
    pub fn get(&self, index: usize) -> VmResult<StackItem> {
        self.state
            .get(index)
            .ok_or_else(|| VmError::invalid_operation_msg(format!("Index out of range: {index}")))
    }

    /// Clones the struct respecting execution limits (mirrors C# Struct.Clone).
    ///
    /// Nested structs are cloned, everything else is shared, and one unit of
    /// the budget is spent per sub item, so the walk is bounded by
    /// `max_stack_size` instead of the native stack.
    pub fn clone_with_limits(&self, limits: &ExecutionEngineLimits) -> VmResult<Self> {
        Ok(self.clone_with_limits_counted(limits)?.0)
    }

    /// Clones the struct like [`clone_with_limits`](Self::clone_with_limits),
    /// also reporting how many clone-budget units were spent.
    ///
    /// neo-vm v3.11.2 `Struct.Clone(limits, out nClonedItems)`. The dynamic
    /// price of SETITEM/APPEND/VALUES charges those units.
    pub fn clone_with_limits_counted(
        &self,
        limits: &ExecutionEngineLimits,
    ) -> VmResult<(Self, i64)> {
        let budget = i64::from(limits.max_stack_size);
        let mut remaining = budget - 1;
        let mut visited = HashSet::new();
        let cloned = self.clone_with_remaining(&mut remaining, &mut visited)?;
        Ok((cloned, budget - remaining))
    }

    /// The traversal of [`clone_with_limits`](Self::clone_with_limits) on an
    /// explicit work stack: a struct nested as deep as `MaxStackSize` is
    /// copied without adding one native frame per level.
    fn clone_with_remaining(
        &self,
        remaining: &mut i64,
        visited: &mut HashSet<usize>,
    ) -> VmResult<Self> {
        /// One struct that is being copied: the rest of its sub items and the
        /// struct they are copied into.
        struct Frame {
            source_id: usize,
            target: Struct,
            items: std::vec::IntoIter<StackItem>,
        }

        let root_id = self.id();
        if !visited.insert(root_id) {
            return Err(VmError::invalid_operation_msg(CLONE_LIMIT_EXCEEDED));
        }

        let clone = Self::new(Vec::new());
        let mut frames = vec![Frame {
            source_id: root_id,
            target: clone.clone(),
            items: self.items().into_iter(),
        }];

        while !frames.is_empty() {
            let last = frames.len() - 1;
            let Some(item) = frames[last].items.next() else {
                visited.remove(&frames[last].source_id);
                frames.pop();
                continue;
            };

            *remaining -= 1;
            if *remaining < 0 {
                return Err(VmError::invalid_operation_msg(CLONE_LIMIT_EXCEEDED));
            }

            let nested = match item {
                StackItem::Struct(inner) => {
                    if !visited.insert(inner.id()) {
                        return Err(VmError::invalid_operation_msg(CLONE_LIMIT_EXCEEDED));
                    }
                    Some(inner)
                }
                shared => {
                    frames[last].target.push(shared)?;
                    None
                }
            };

            if let Some(inner) = nested {
                let target = Self::new(Vec::new());
                frames[last]
                    .target
                    .push(StackItem::Struct(target.clone()))?;
                frames.push(Frame {
                    source_id: inner.id(),
                    target,
                    items: inner.items().into_iter(),
                });
            }
        }

        Ok(clone)
    }
}
