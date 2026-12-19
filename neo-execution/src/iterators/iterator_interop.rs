use neo_vm::stack_item::InteropInterface as VmInteropInterface;
use std::any::Any;
use std::sync::{Arc, Weak};

/// Interop interface wrapper exposing a storage iterator to the VM (C# `StorageIterator`).
#[derive(Debug)]
pub struct IteratorInterop {
    id: u32,
    alive: Arc<()>,
}

impl IteratorInterop {
    /// Creates an iterator interop with the given engine-side id.
    pub fn new(id: u32) -> Self {
        Self {
            id,
            alive: Arc::new(()),
        }
    }

    /// Returns a weak token tied to this interop handle's lifetime on the VM stack.
    #[must_use]
    pub(crate) fn weak_token(&self) -> Weak<()> {
        Arc::downgrade(&self.alive)
    }

    /// Returns the engine-side iterator id.
    pub fn id(&self) -> u32 {
        self.id
    }
}

impl VmInteropInterface for IteratorInterop {
    fn interface_type(&self) -> &str {
        "StorageIterator"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
