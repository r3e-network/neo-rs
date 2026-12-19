#![allow(unsafe_code)]
//! Jump table module for the Neo Virtual Machine.
//!
//! This module provides the jump table implementation used in the Neo VM.

pub mod bitwisee; // Matches JumpTable.Bitwisee.cs
pub mod compound; // Matches JumpTable.Compound.cs
pub mod control; // Matches JumpTable.Control.cs
pub mod numeric; // Matches JumpTable.Numeric.cs
pub mod push; // Matches JumpTable.Push.cs
pub mod slot; // Matches JumpTable.Slot.cs
pub mod splice; // Matches JumpTable.Splice.cs
pub mod stack; // Matches JumpTable.Stack.cs
pub mod types; // Matches JumpTable.Types.cs

use crate::Instruction;
use crate::OpCode;
use crate::StackValue;
use crate::error::VmError;
use crate::error::VmResult;
use crate::evaluation_stack::EvaluationStack;
use crate::execution_context::ExecutionContext;
use crate::execution_engine::ExecutionEngine;
use crate::stack_item::StackItem;

/// A handler for a VM instruction.
pub type InstructionHandler = fn(&mut ExecutionEngine, &Instruction) -> VmResult<()>;

/// The context the instruction being executed belongs to.
#[inline]
pub(crate) fn require_context(engine: &mut ExecutionEngine) -> VmResult<&mut ExecutionContext> {
    engine
        .current_context_mut()
        .ok_or_else(|| VmError::invalid_operation_msg("No current context"))
}

/// Wraps a failure reported by the semantics layer as a VM error.
#[inline]
pub(crate) fn semantics_error(error: String) -> VmError {
    VmError::invalid_operation_msg(error)
}

/// Pops an operand as the value the numeric/bitwise semantics layer operates on.
///
/// `Buffer` is intentionally rejected here because C# `Buffer` does not override
/// `GetInteger()` and cannot participate in numeric/bitwise opcodes.
#[inline]
pub(crate) fn value_from_stack_item(item: StackItem) -> VmResult<StackValue> {
    match item {
        StackItem::Null => Ok(StackValue::Null),
        StackItem::Boolean(value) => Ok(StackValue::Boolean(value)),
        StackItem::Integer(value) => Ok(match value.to_i64() {
            Some(v) => StackValue::Integer(v),
            None => StackValue::BigInteger(value.to_signed_bytes_le()),
        }),
        StackItem::ByteString(bytes) => Ok(StackValue::ByteString(bytes.into_vec())),
        _ => Err(VmError::invalid_type_simple(
            "Expected primitive numeric operand",
        )),
    }
}

/// Pops an operand supporting `GetSpan()` semantics (`Boolean`, `Integer`, `ByteString`, `Buffer`)
/// without recursing into compound items.
#[inline]
pub(crate) fn span_value_from_stack_item(item: StackItem) -> VmResult<StackValue> {
    match item {
        StackItem::Boolean(value) => Ok(StackValue::Boolean(value)),
        StackItem::Integer(value) => Ok(match value.to_i64() {
            Some(v) => StackValue::Integer(v),
            None => StackValue::BigInteger(value.to_signed_bytes_le()),
        }),
        StackItem::ByteString(bytes) => Ok(StackValue::ByteString(bytes.into_vec())),
        StackItem::Buffer(buffer) => Ok(StackValue::Buffer(buffer.data())),
        _ => Err(VmError::invalid_type_simple(
            "Expected GetSpan-compatible operand",
        )),
    }
}

/// Pushes a value the semantics layer produced onto `stack`.
#[inline]
pub(crate) fn push_stack_value_to_stack(
    stack: &mut EvaluationStack,
    value: StackValue,
) -> VmResult<()> {
    let item = match value {
        StackValue::Null => StackItem::Null,
        StackValue::Boolean(b) => StackItem::from_bool(b),
        StackValue::Integer(v) => StackItem::from_i64(v),
        StackValue::BigInteger(bytes) => {
            StackItem::from_int(num_bigint::BigInt::from_signed_bytes_le(&bytes))
        }
        StackValue::ByteString(bytes) => StackItem::from_byte_string(bytes),
        StackValue::Buffer(bytes) => StackItem::from_buffer(bytes),
        other => StackItem::try_from(other)?,
    };
    stack.push(item)
}

/// Pushes a value the semantics layer produced back onto the evaluation stack.
#[inline]
pub(crate) fn push_stack_value(ctx: &mut ExecutionContext, value: StackValue) -> VmResult<()> {
    push_stack_value_to_stack(&mut ctx.evaluation_stack_mut(), value)
}

/// Runs the binary operator `op` over the two top-most operands.
///
/// Every binary numeric and bitwise opcode has this shape, so the pop order
/// (`right` before `left`) is stated once instead of per opcode family.
pub(crate) fn binary_op(
    engine: &mut ExecutionEngine,
    op: fn(StackValue, StackValue) -> Result<StackValue, String>,
) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let right = value_from_stack_item(ctx.pop()?)?;
    let left = value_from_stack_item(ctx.pop()?)?;
    let result = op(left, right).map_err(semantics_error)?;
    push_stack_value(ctx, result)
}

macro_rules! register_jump_handlers {
    ($jump_table:expr_2021; $($opcode:expr_2021 => $handler:expr_2021),+ $(,)?) => {
        $(
            $jump_table.register($opcode, $handler);
        )+
    };
}

pub(crate) use register_jump_handlers;

/// Represents a jump table for the VM.
#[derive(Clone)]
pub struct JumpTable {
    /// The handlers for each opcode.
    /// Uses a fixed-size array of 256 entries (one for each possible byte value)
    /// exactly matching the C# implementation which uses `DelAction`[] Table = new `DelAction`[byte.MaxValue]
    ///
    /// This field is public to allow direct access for performance-critical
    /// instruction dispatch in the execution loop.
    pub(crate) handlers: [Option<InstructionHandler>; 256],
}

impl std::fmt::Debug for JumpTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let registered = self.handlers.iter().filter(|h| h.is_some()).count();
        f.debug_struct("JumpTable")
            .field("registered_handlers", &registered)
            .finish_non_exhaustive()
    }
}

impl Default for JumpTable {
    fn default() -> Self {
        Self::new()
    }
}

use std::sync::OnceLock;

/// The default jump table.
static DEFAULT: OnceLock<JumpTable> = OnceLock::new();

/// The jump table used below the `HF_Huyao` hardfork.
static NOT_HUYAO: OnceLock<JumpTable> = OnceLock::new();

impl JumpTable {
    /// Creates a new jump table.
    #[must_use]
    pub fn new() -> Self {
        let mut jump_table = Self {
            handlers: [None; 256],
        };

        // Register default handlers
        jump_table.register_default_handlers();

        jump_table
    }

    /// Returns a static reference to the default jump table without cloning.
    #[must_use]
    pub fn static_default() -> &'static Self {
        DEFAULT.get_or_init(Self::new)
    }

    /// Gets the default jump table.
    #[allow(clippy::should_implement_trait)]
    pub fn default() -> Self {
        Self::static_default().clone()
    }

    /// Returns a static reference to the pre-`HF_Huyao` jump table without cloning.
    #[must_use]
    pub fn static_not_huyao() -> &'static Self {
        NOT_HUYAO.get_or_init(Self::compose_not_huyao)
    }

    /// Gets the jump table used below the `HF_Huyao` hardfork (C#
    /// `NotHuyaoJumpTable`): the default table with the pre-neo-vm-PR-606
    /// `SETITEM`, pre-PR-575 `ROLL`, and pointer reference-identity `CALLA` /
    /// `EQUAL` / `NOTEQUAL` behaviours restored.
    #[must_use]
    pub fn not_huyao() -> Self {
        Self::static_not_huyao().clone()
    }

    /// Builds the pre-`HF_Huyao` jump table (C# `ComposeNotHuyaoJumpTable`).
    fn compose_not_huyao() -> Self {
        let mut table = Self::new();

        // Before https://github.com/neo-project/neo-vm/pull/606
        table.register(OpCode::SETITEM, compound::set_item_before_606);
        // Before https://github.com/neo-project/neo-vm/pull/575
        table.register(OpCode::ROLL, stack::roll_before_575);
        // Pointer script identity (`ReferenceEquals`) prior to HF_Huyao
        table.register(OpCode::CALLA, control::calla_before_huyao);
        table.register(OpCode::EQUAL, bitwisee::equal_before_huyao);
        table.register(OpCode::NOTEQUAL, bitwisee::not_equal_before_huyao);

        table
    }

    /// Registers a handler for an opcode.
    ///
    /// The single way to store a handler: the per-family `register_handlers`
    /// functions and the pre-`HF_Huyao` overrides all go through it.
    #[inline]
    pub fn register(&mut self, opcode: OpCode, handler: InstructionHandler) {
        let idx = usize::from(opcode.byte());
        debug_assert!(idx < self.handlers.len());
        // SAFETY: OpCode::byte() returns a u8 (0..=255) and handlers has 256 entries.
        unsafe {
            *self.handlers.get_unchecked_mut(idx) = Some(handler);
        }
    }

    /// Gets the handler for an opcode.
    /// This matches the C# implementation's indexer get accessor.
    #[inline(always)]
    #[must_use]
    pub fn get_handler(&self, opcode: OpCode) -> Option<InstructionHandler> {
        self.get_handler_by_u8(opcode.byte())
    }

    /// Gets the handler for a raw `u8` opcode value.
    ///
    /// This is used in the hot execution loop where the opcode is already a `u8`.
    /// The `debug_assert` catches out-of-bounds access in debug builds while
    /// maintaining zero overhead in release builds.
    #[inline(always)]
    #[must_use]
    pub fn get_handler_by_u8(&self, opcode_byte: u8) -> Option<InstructionHandler> {
        let idx = usize::from(opcode_byte);
        debug_assert!(idx < self.handlers.len());
        // SAFETY: opcode_byte is u8 (0..=255) and handlers has exactly 256 entries,
        // so the index is always in bounds.
        unsafe { *self.handlers.get_unchecked(idx) }
    }

    /// Executes an instruction.
    pub fn execute(&self, engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
        if let Some(handler) = self.get_handler(instruction.opcode()) {
            handler(engine, instruction)
        } else {
            self.invalid_opcode(engine, instruction)
        }
    }

    /// Handles an invalid opcode.
    pub fn invalid_opcode(
        &self,
        _engine: &mut ExecutionEngine,
        instruction: &Instruction,
    ) -> VmResult<()> {
        Err(VmError::unsupported_operation(format!(
            "Unsupported opcode: {:?}",
            instruction.opcode()
        )))
    }

    /// Registers the default handlers for all opcodes.
    fn register_default_handlers(&mut self) {
        // Register bitwisee handlers
        bitwisee::register_handlers(self);

        // Register compound handlers
        compound::register_handlers(self);

        // Register control handlers
        control::register_handlers(self);

        // Register numeric handlers
        numeric::register_handlers(self);

        // Register push handlers
        push::register_handlers(self);

        // Register slot handlers
        slot::register_handlers(self);

        // Register splice handlers
        splice::register_handlers(self);

        // Register stack handlers
        stack::register_handlers(self);

        // Register types handlers
        types::register_handlers(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jump_table_creation() {
        let jump_table = JumpTable::new();

        // Check that all opcodes have handlers
        for opcode in OpCode::ALL {
            assert!(
                jump_table.get_handler(opcode).is_some(),
                "No handler for opcode: {opcode:?}"
            );
        }
    }

    #[test]
    fn test_jump_table_register() -> Result<(), Box<dyn std::error::Error>> {
        let mut jump_table = JumpTable::new();

        // Define a custom handler
        fn custom_handler(
            _engine: &mut ExecutionEngine,
            _instruction: &Instruction,
        ) -> VmResult<()> {
            Ok(())
        }

        // Register the custom handler
        jump_table.register(OpCode::NOP, custom_handler);

        // Check that the handler was registered
        assert_eq!(
            jump_table
                .get_handler(OpCode::NOP)
                .ok_or("Index out of bounds")? as *const () as usize,
            custom_handler as *const () as usize
        );
        Ok(())
    }

    #[test]
    fn test_jump_table_default() {
        // Get the default jump table
        let jump_table = JumpTable::default();

        // Check that all opcodes have handlers
        for opcode in OpCode::ALL {
            assert!(
                jump_table.get_handler(opcode).is_some(),
                "No handler for opcode: {opcode:?}"
            );
        }
    }

    #[test]
    fn test_jump_table_invalid_opcode() {
        let jump_table = JumpTable::new();

        // Create a mock engine and instruction
        let mut engine = ExecutionEngine::new(None);
        let instruction = Instruction::new(OpCode::NOP, &[]);

        let mut jump_table = jump_table.clone();
        jump_table.handlers[OpCode::NOP as usize] = None;

        // Execute the instruction
        let result = jump_table.execute(&mut engine, &instruction);

        assert!(result.is_err());
    }
}
