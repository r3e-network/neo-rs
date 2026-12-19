//! Push operations for the Neo Virtual Machine.
//!
//! This module provides the push operation handlers for the Neo VM.

use crate::Instruction;
use crate::OpCode;
use crate::error::VmError;
use crate::error::VmResult;
use crate::execution_engine::ExecutionEngine;
use crate::jump_table::{JumpTable, register_jump_handlers, require_context};
use crate::stack_item::StackItem;
use num_bigint::BigInt;

/// Registers the push operation handlers.
pub fn register_handlers(jump_table: &mut JumpTable) {
    register_jump_handlers![
        jump_table;
        OpCode::PUSHINT8 => push_int8,
        OpCode::PUSHINT16 => push_int16,
        OpCode::PUSHINT32 => push_int32,
        OpCode::PUSHINT64 => push_int64,
        OpCode::PUSHINT128 => push_int128,
        OpCode::PUSHINT256 => push_int256,
        OpCode::PUSHA => push_a,
        OpCode::PUSHNULL => push_null,
        OpCode::PUSHDATA1 => push_data,
        OpCode::PUSHDATA2 => push_data,
        OpCode::PUSHDATA4 => push_data,
        OpCode::PUSHM1 => push_m1,
        OpCode::PUSH0 => push_0,
        OpCode::PUSH1 => push_1,
        OpCode::PUSH2 => push_2,
        OpCode::PUSH3 => push_3,
        OpCode::PUSH4 => push_4,
        OpCode::PUSH5 => push_5,
        OpCode::PUSH6 => push_6,
        OpCode::PUSH7 => push_7,
        OpCode::PUSH8 => push_8,
        OpCode::PUSH9 => push_9,
        OpCode::PUSH10 => push_10,
        OpCode::PUSH11 => push_11,
        OpCode::PUSH12 => push_12,
        OpCode::PUSH13 => push_13,
        OpCode::PUSH14 => push_14,
        OpCode::PUSH15 => push_15,
        OpCode::PUSH16 => push_16,
        OpCode::PUSHT => push_t,
        OpCode::PUSHF => push_f,
    ];
}

/// Generates the fixed-width small-integer push handlers: each reads its
/// operand and pushes it as an integer.
macro_rules! push_small_int {
    ($($name:ident => $read:ident),* $(,)?) => {
        $(
            #[inline]
            fn $name(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
                let value = instruction.$read()?;
                require_context(engine)?.push(StackItem::from_i64(i64::from(value)))
            }
        )*
    };
}

push_small_int! {
    push_int8 => read_i8_operand,
    push_int16 => read_i16_operand,
    push_int32 => read_i32_operand,
    push_int64 => read_i64_operand,
}

/// Pushes the operand as a signed little-endian integer of the opcode's
/// fixed width (PUSHINT128/PUSHINT256).
fn push_fixed_width_int(
    engine: &mut ExecutionEngine,
    instruction: &Instruction,
    width: usize,
) -> VmResult<()> {
    let bytes = instruction.operand();
    if bytes.len() != width {
        let opcode = width * 8;
        return Err(VmError::invalid_instruction_msg(format!(
            "Expected {width} bytes for PUSHINT{opcode}, got {}",
            bytes.len()
        )));
    }
    if width == 16
        && let Ok(bytes16) = <[u8; 16]>::try_from(bytes)
    {
        let value = i128::from_le_bytes(bytes16);
        if let Ok(small) = i64::try_from(value) {
            return require_context(engine)?.push(StackItem::from_i64(small));
        }
    }
    let value = BigInt::from_signed_bytes_le(bytes);
    require_context(engine)?.push(StackItem::from_int(value))
}

/// Implements the PUSHINT128 operation.
fn push_int128(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    push_fixed_width_int(engine, instruction, 16)
}

/// Implements the PUSHINT256 operation.
fn push_int256(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    push_fixed_width_int(engine, instruction, 32)
}

/// Implements the PUSHA operation.
fn push_a(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let context = require_context(engine)?;
    let offset = instruction.read_i32_operand()?;
    let current_ip = context.instruction_pointer();
    let address = i32::try_from(current_ip)
        .ok()
        .and_then(|ip| ip.checked_add(offset))
        .ok_or_else(|| VmError::invalid_operation_msg("PUSHA address overflow"))?;
    let script_len = context.script().len();

    if address < 0 || address > script_len as i32 {
        return Err(VmError::invalid_operation_msg(format!(
            "Address out of bounds: {address}"
        )));
    }

    let script = context.script_arc();
    context.push(StackItem::from_pointer(script, address as usize))
}

/// Implements the PUSHNULL operation.
#[inline]
fn push_null(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    engine.push(StackItem::Null)
}

/// Unified PUSHDATA handler for PUSHDATA1, PUSHDATA2, PUSHDATA4.
/// The instruction already contains the parsed operand data.
fn push_data(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let data = instruction.operand();
    engine
        .limits()
        .assert_max_item_size(data.len())
        .map_err(VmError::invalid_operand_msg)?;
    let ctx = require_context(engine)?;
    let item = if data.len() <= crate::stack_item::VM_BYTES_INLINE_CAP {
        StackItem::from_byte_string(data)
    } else {
        let prefix_len = match instruction.opcode() {
            OpCode::PUSHDATA1 => 2,
            OpCode::PUSHDATA2 => 3,
            OpCode::PUSHDATA4 => 5,
            _ => 0,
        };
        let ip = ctx.instruction_pointer();
        let offset = ip.saturating_add(prefix_len);
        let script = ctx.script();
        if prefix_len > 0
            && offset.saturating_add(data.len()) <= script.len()
            && &script.as_bytes()[offset..offset + data.len()] == data
        {
            StackItem::ByteString(crate::stack_item::VmBytes::from_shared_slice(
                script.shared_bytes_handle(),
                offset,
                data.len(),
            ))
        } else {
            StackItem::from_byte_string(data)
        }
    };
    ctx.push(item)
}

// Small integer push operations - all use the same pattern
/// Generates the fixed-small-integer push handlers: each pushes one constant.
macro_rules! push_fixed_int {
    ($($name:ident => $value:expr),* $(,)?) => {
        $(
            #[inline]
            fn $name(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
                engine.push(StackItem::from_i64($value))
            }
        )*
    };
}

push_fixed_int! {
    push_m1 => -1,
    push_0 => 0,
    push_1 => 1,
    push_2 => 2,
    push_3 => 3,
    push_4 => 4,
    push_5 => 5,
    push_6 => 6,
    push_7 => 7,
    push_8 => 8,
    push_9 => 9,
    push_10 => 10,
    push_11 => 11,
    push_12 => 12,
    push_13 => 13,
    push_14 => 14,
    push_15 => 15,
    push_16 => 16,
}

/// Implements the PUSHT operation.
#[inline]
fn push_t(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    engine.push(StackItem::from_bool(true))
}

/// Implements the PUSHF operation.
#[inline]
fn push_f(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    engine.push(StackItem::from_bool(false))
}
