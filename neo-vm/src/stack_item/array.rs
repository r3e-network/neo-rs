//! Array stack item implementation for the Neo Virtual Machine.
//!
//! This module provides the Array stack item implementation used in the Neo VM.

use crate::StackItemType;
use crate::error::VmResult;
use crate::reference_counter::{StackReferenceRelease, SubItems};
use crate::stack_item::StackItem;
use crate::stack_item::compound::Compound;

use super::compound::compound_wrapper;

/// Diagnostic reported when an array is mutated after being frozen.
const READ_ONLY: &str = "The array is readonly, can not modify.";
/// Diagnostic reported when an item is popped from an empty array.
const EMPTY: &str = "Array is empty";

compound_wrapper!(
    /// Represents an array of stack items in the VM.
    ///
    /// The state and its locking live in [`Compound`]; this wrapper only adds the
    /// array's type tag and diagnostics.
    Array,
    "array",
    read_only: READ_ONLY,
    empty: EMPTY,
);

impl Array {
    /// Gets the item at the specified index.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<StackItem> {
        self.state.get(index)
    }

    /// Inserts an item at the specified index.
    pub fn insert(&self, index: usize, item: StackItem) -> VmResult<()> {
        self.state.insert(index, item)
    }
}

impl IntoIterator for Array {
    type Item = StackItem;
    type IntoIter = std::vec::IntoIter<StackItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.items().into_iter()
    }
}

impl IntoIterator for &Array {
    type Item = StackItem;
    type IntoIter = std::vec::IntoIter<StackItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.items().into_iter()
    }
}
