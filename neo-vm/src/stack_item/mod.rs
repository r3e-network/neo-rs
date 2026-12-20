//! Stack item module for the Neo Virtual Machine.
//!
//! This module provides the stack item types used in the Neo VM.

/// Array stack item type.
pub mod array;
/// Buffer stack item type.
pub mod buffer;
/// Shared state of the compound (array and struct) stack item types.
pub(crate) mod compound;
/// Core stack item enum and operations.
pub mod item;
/// Map stack item type.
pub mod map;
/// Pointer stack item type.
pub mod pointer;
/// Struct stack item type.
pub mod struct_item;
/// Compact immutable VM byte string.
pub mod vm_bytes;
/// VM integer stack item.
pub mod vm_integer;

pub use array::Array;
pub use buffer::Buffer;
pub use item::InteropInterface;
pub use item::StackItem;
pub use map::Map;
pub use pointer::Pointer;
pub use struct_item::Struct;
pub use vm_bytes::{VM_BYTES_INLINE_CAP, VmBytes};
pub use vm_integer::{VmInteger, VmIntegerView};
