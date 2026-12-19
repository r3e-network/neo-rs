//! StorageContext - matches C# Neo.SmartContract.StorageContext exactly
//!
//! The storage context is an application-host concept: it identifies the
//! contract whose storage a syscall reads or writes and whether that access is
//! read-only. It owns no VM execution semantics, so it lives with the
//! application engine instead of the virtual machine.

use neo_vm::StackItem;
use neo_vm::stack_item::InteropInterface;

/// The storage context used to read and write data in smart contracts (matches C# StorageContext)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageContext {
    /// The id of the contract that owns the context
    pub id: i32,

    /// Indicates whether the context is read-only
    pub is_read_only: bool,
}

impl StorageContext {
    /// Creates a new storage context
    pub fn new(id: i32, is_read_only: bool) -> Self {
        Self { id, is_read_only }
    }

    /// Creates a read-only storage context
    pub fn read_only(id: i32) -> Self {
        Self {
            id,
            is_read_only: true,
        }
    }

    /// Creates a read-write storage context
    pub fn read_write(id: i32) -> Self {
        Self {
            id,
            is_read_only: false,
        }
    }

    /// Converts to read-only context
    pub fn as_read_only(&self) -> Self {
        Self {
            id: self.id,
            is_read_only: true,
        }
    }

    /// Puts the context on the evaluation stack.
    ///
    /// A context is a grant of access to one contract's storage, so it travels
    /// as an interop object, as in C#: a script can only hand on a context the
    /// engine issued, never assemble one naming a contract of its choosing.
    pub fn to_stack_item(&self) -> StackItem {
        StackItem::from_interface(StorageContextObject(self.clone()))
    }

    /// Reads a context popped from the stack: only one the engine issued.
    pub fn from_stack_item(item: &StackItem) -> Result<Self, String> {
        item.as_interface::<StorageContextObject>()
            .map(|context| context.0.clone())
            .map_err(|error| {
                format!("StorageContext stack representation must be a storage context: {error}")
            })
    }
}

/// The [`StackItem::InteropInterface`] payload of a [`StorageContext`].
#[derive(Debug)]
struct StorageContextObject(StorageContext);

impl InteropInterface for StorageContextObject {
    fn interface_type(&self) -> &str {
        "StorageContext"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
