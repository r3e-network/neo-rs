//! Splice operations for the Neo Virtual Machine.
//!
//! This module provides the splice operation handlers for the Neo VM.

use crate::error::VmError;
use crate::error::VmResult;
use crate::evaluation_stack::EvaluationStack;
use crate::execution_engine::ExecutionEngine;
use crate::jump_table::{JumpTable, register_jump_handlers, require_context};
use crate::stack_item::StackItem;
use crate::{Instruction, OpCode};
use num_traits::ToPrimitive;

#[inline]
fn encode_signed_i128_le(value: i128) -> ([u8; 16], usize) {
    if value == 0 {
        return ([0u8; 16], 0);
    }
    let raw = value.to_le_bytes();
    let mut len = 16usize;
    while len > 1 {
        let msb = raw[len - 1];
        let next = raw[len - 2];
        if (msb == 0x00 && (next & 0x80) == 0) || (msb == 0xFF && (next & 0x80) != 0) {
            len -= 1;
        } else {
            break;
        }
    }
    (raw, len)
}

/// Borrows the raw `GetSpan()` bytes of a NeoVM splice operand without
/// allocating an intermediate `StackValue` or copying `ByteString`/`Buffer` data.
#[inline]
fn with_span_bytes<R>(item: &StackItem, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    match item {
        StackItem::ByteString(bytes) => Some(f(bytes.as_slice())),
        StackItem::Buffer(buffer) => Some(buffer.with_data(f)),
        StackItem::Boolean(value) => {
            let b = [u8::from(*value)];
            Some(f(&b))
        }
        StackItem::Integer(integer) => {
            if let Some(v) = integer.to_i128() {
                let (buf, len) = encode_signed_i128_le(v);
                Some(f(&buf[..len]))
            } else {
                let bytes = integer.to_signed_bytes_le();
                Some(f(&bytes))
            }
        }
        _ => None,
    }
}

#[inline]
fn span_bytes_len(item: &StackItem) -> Option<usize> {
    match item {
        StackItem::ByteString(bytes) => Some(bytes.len()),
        StackItem::Buffer(buffer) => Some(buffer.len()),
        StackItem::Boolean(_) => Some(1),
        StackItem::Integer(integer) => {
            if let Some(v) = integer.to_i128() {
                Some(encode_signed_i128_le(v).1)
            } else {
                Some(integer.to_signed_bytes_le().len())
            }
        }
        _ => None,
    }
}

#[inline]
fn pop_i64(stack: &mut EvaluationStack, err_msg: &'static str) -> VmResult<i64> {
    let item = stack.pop()?;
    match item.try_to_i64() {
        Some(v) => Ok(v),
        None => item
            .into_int()?
            .to_i64()
            .ok_or_else(|| VmError::invalid_operation_msg(err_msg)),
    }
}

/// Registers the splice operation handlers.
pub fn register_handlers(jump_table: &mut JumpTable) {
    register_jump_handlers![
        jump_table;
        OpCode::NEWBUFFER => new_buffer,
        OpCode::MEMCPY => memcpy,
        OpCode::CAT => cat,
        OpCode::SUBSTR => substr,
        OpCode::LEFT => left,
        OpCode::RIGHT => right,
    ];
}

/// Implements the NEWBUFFER operation.
fn new_buffer(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let max_item_size = engine.limits().max_item_size as usize;
    // v3.11.2 NewBuffer collects the buffer length it pushed.
    let length = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();
        let size = pop_i64(&mut stack, "Invalid buffer size")?;
        if size < 0 {
            return Err(VmError::invalid_operation_msg(
                "NEWBUFFER: negative buffer size",
            ));
        }
        let len = usize::try_from(size)
            .map_err(|_| VmError::invalid_operation_msg("NEWBUFFER: buffer size exceeds limit"))?;
        if len > max_item_size {
            return Err(VmError::invalid_operation_msg(
                "NEWBUFFER: buffer size exceeds limit",
            ));
        }
        stack.push(StackItem::from_buffer(vec![0u8; len]))?;
        size
    };
    engine.collect_op_length(length);
    Ok(())
}

/// Implements the MEMCPY operation.
fn memcpy(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2 Memcpy collects the byte count it copied.
    let count = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();

        // Pop order matches C#: count, src_index, src, dst_index, dst
        let count = pop_i64(&mut stack, "Invalid count")?;
        let src_offset = pop_i64(&mut stack, "Invalid source offset")?;
        let src = stack.pop()?;
        let dst_offset = pop_i64(&mut stack, "Invalid destination offset")?;
        let dst = stack.pop()?;

        let StackItem::Buffer(dst_buf) = dst else {
            return Err(VmError::invalid_type_simple(
                "Expected Buffer for destination",
            ));
        };

        let same_buffer =
            matches!(&src, StackItem::Buffer(src_buf) if src_buf.id() == dst_buf.id());

        let validate_and_copy = |dst_data: &mut [u8], src_data: &[u8]| -> VmResult<()> {
            if count < 0 || src_offset < 0 || dst_offset < 0 {
                return Err(VmError::invalid_operation_msg("MEMCPY: negative argument"));
            }
            let (count_u, src_u, dst_u) =
                (count as usize, src_offset as usize, dst_offset as usize);
            let src_end = src_u.checked_add(count_u).ok_or_else(|| {
                VmError::invalid_operation_msg("MEMCPY: source range out of bounds")
            })?;
            if src_end > src_data.len() {
                return Err(VmError::invalid_operation_msg(
                    "MEMCPY: source range out of bounds",
                ));
            }
            let dst_end = dst_u.checked_add(count_u).ok_or_else(|| {
                VmError::invalid_operation_msg("MEMCPY: destination range out of bounds")
            })?;
            if dst_end > dst_data.len() {
                return Err(VmError::invalid_operation_msg(
                    "MEMCPY: destination range out of bounds",
                ));
            }
            dst_data[dst_u..dst_end].copy_from_slice(&src_data[src_u..src_end]);
            Ok(())
        };

        if same_buffer {
            dst_buf.with_data_mut(|dst_data| -> VmResult<()> {
                if count < 0 || src_offset < 0 || dst_offset < 0 {
                    return Err(VmError::invalid_operation_msg("MEMCPY: negative argument"));
                }
                let (count_u, src_u, dst_u) =
                    (count as usize, src_offset as usize, dst_offset as usize);
                let src_end = src_u.checked_add(count_u).ok_or_else(|| {
                    VmError::invalid_operation_msg("MEMCPY: source range out of bounds")
                })?;
                if src_end > dst_data.len() {
                    return Err(VmError::invalid_operation_msg(
                        "MEMCPY: source range out of bounds",
                    ));
                }
                let dst_end = dst_u.checked_add(count_u).ok_or_else(|| {
                    VmError::invalid_operation_msg("MEMCPY: destination range out of bounds")
                })?;
                if dst_end > dst_data.len() {
                    return Err(VmError::invalid_operation_msg(
                        "MEMCPY: destination range out of bounds",
                    ));
                }
                dst_data.copy_within(src_u..src_end, dst_u);
                Ok(())
            })?;
        } else {
            let copied = with_span_bytes(&src, |src_data| {
                dst_buf.with_data_mut(|dst_data| validate_and_copy(dst_data, src_data))
            })
            .ok_or_else(|| {
                VmError::invalid_type_simple("Expected ByteString or Buffer for source")
            })?;
            copied?;
        }
        count
    };
    engine.collect_op_length(count);
    Ok(())
}

/// Implements the CAT operation.
///
/// # Security Note
/// This operation enforces `MaxItemSize` limits before allocating the concatenated
/// result to prevent memory exhaustion attacks via incremental `ByteString` building.
fn cat(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let max_item_size = engine.limits().max_item_size as usize;
    // v3.11.2 Cat collects the concatenated length (x1.Length + x2.Length).
    let length = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();

        let x2 = stack.pop()?;
        let x1 = stack.pop()?;

        let len2 = span_bytes_len(&x2).ok_or_else(|| {
            VmError::invalid_type_simple("Expected GetSpan-compatible CAT operand")
        })?;
        let len1 = span_bytes_len(&x1).ok_or_else(|| {
            VmError::invalid_type_simple("Expected GetSpan-compatible CAT operand")
        })?;
        let total_len = len1.saturating_add(len2);
        if total_len > max_item_size {
            return Err(VmError::invalid_operation_msg(
                "CAT: result exceeds max item size",
            ));
        }

        let mut out = Vec::with_capacity(total_len);
        with_span_bytes(&x1, |b| out.extend_from_slice(b)).ok_or_else(|| {
            VmError::invalid_type_simple("Expected GetSpan-compatible CAT operand")
        })?;
        with_span_bytes(&x2, |b| out.extend_from_slice(b)).ok_or_else(|| {
            VmError::invalid_type_simple("Expected GetSpan-compatible CAT operand")
        })?;
        stack.push(StackItem::from_buffer(out))?;
        total_len
    };
    engine.collect_op_length(length as i64);
    Ok(())
}

/// Implements the SUBSTR operation.
fn substr(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2 SubStr collects the byte count it pushed.
    let count = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();

        let count = pop_i64(&mut stack, "Invalid count")?;
        let offset = pop_i64(&mut stack, "Invalid offset")?;
        let value = stack.pop()?;
        let slice = with_span_bytes(&value, |bytes| -> VmResult<Vec<u8>> {
            if offset < 0 || count < 0 {
                return Err(VmError::invalid_operation_msg(
                    "SUBSTR: negative index or count",
                ));
            }
            let (start, len) = (offset as usize, count as usize);
            let end = start
                .checked_add(len)
                .ok_or_else(|| VmError::invalid_operation_msg("SUBSTR: range out of bounds"))?;
            if end > bytes.len() {
                return Err(VmError::invalid_operation_msg(
                    "SUBSTR: range out of bounds",
                ));
            }
            Ok(bytes[start..end].to_vec())
        })
        .ok_or_else(|| {
            VmError::invalid_type_simple("Expected GetSpan-compatible SUBSTR value")
        })??;
        stack.push(StackItem::from_buffer(slice))?;
        count
    };
    engine.collect_op_length(count);
    Ok(())
}

/// Implements the LEFT operation.
fn left(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2 Left collects the byte count it pushed.
    let count = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();

        let count = pop_i64(&mut stack, "Invalid count")?;
        let value = stack.pop()?;
        let slice = with_span_bytes(&value, |bytes| -> VmResult<Vec<u8>> {
            if count < 0 {
                return Err(VmError::invalid_operation_msg("LEFT: negative count"));
            }
            let len = count as usize;
            if len > bytes.len() {
                return Err(VmError::invalid_operation_msg("LEFT: count exceeds length"));
            }
            Ok(bytes[..len].to_vec())
        })
        .ok_or_else(|| VmError::invalid_type_simple("Expected GetSpan-compatible LEFT value"))??;
        stack.push(StackItem::from_buffer(slice))?;
        count
    };
    engine.collect_op_length(count);
    Ok(())
}

/// Implements the RIGHT operation.
fn right(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2 Right collects the byte count it pushed.
    let count = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();

        let count = pop_i64(&mut stack, "Invalid count")?;
        let value = stack.pop()?;
        let slice = with_span_bytes(&value, |bytes| -> VmResult<Vec<u8>> {
            if count < 0 {
                return Err(VmError::invalid_operation_msg("RIGHT: negative count"));
            }
            let len = count as usize;
            if len > bytes.len() {
                return Err(VmError::invalid_operation_msg(
                    "RIGHT: count exceeds length",
                ));
            }
            Ok(bytes[bytes.len() - len..].to_vec())
        })
        .ok_or_else(|| VmError::invalid_type_simple("Expected GetSpan-compatible RIGHT value"))??;
        stack.push(StackItem::from_buffer(slice))?;
        count
    };
    engine.collect_op_length(count);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutionEngineLimits, Script, VmState as VMState};

    #[test]
    fn custom_max_item_size_limits_newbuffer_cat_and_haskey() {
        let limits = ExecutionEngineLimits {
            max_item_size: 16,
            ..ExecutionEngineLimits::default()
        };

        let mut engine = ExecutionEngine::new(None);
        engine.set_limits(limits);
        engine
            .load_script(
                Script::new_relaxed(vec![OpCode::NEWBUFFER.byte(), OpCode::RET.byte()]),
                -1,
                0,
            )
            .unwrap();
        engine.push(StackItem::from_i64(16)).unwrap();
        assert_eq!(engine.execute(), VMState::HALT);

        let mut engine = ExecutionEngine::new(None);
        engine.set_limits(limits);
        engine
            .load_script(
                Script::new_relaxed(vec![OpCode::NEWBUFFER.byte(), OpCode::RET.byte()]),
                -1,
                0,
            )
            .unwrap();
        engine.push(StackItem::from_i64(17)).unwrap();
        assert_eq!(engine.execute(), VMState::FAULT);

        let mut engine = ExecutionEngine::new(None);
        engine.set_limits(limits);
        engine
            .load_script(
                Script::new_relaxed(vec![OpCode::CAT.byte(), OpCode::RET.byte()]),
                -1,
                0,
            )
            .unwrap();
        engine
            .push(StackItem::from_byte_string(vec![1u8; 8]))
            .unwrap();
        engine
            .push(StackItem::from_byte_string(vec![2u8; 9]))
            .unwrap();
        assert_eq!(engine.execute(), VMState::FAULT);

        let mut engine = ExecutionEngine::new(None);
        engine.set_limits(limits);
        engine
            .load_script(
                Script::new_relaxed(vec![OpCode::HASKEY.byte(), OpCode::RET.byte()]),
                -1,
                0,
            )
            .unwrap();
        engine
            .push(StackItem::from_byte_string(vec![0u8; 4]))
            .unwrap();
        engine.push(StackItem::from_i64(16)).unwrap();
        assert_eq!(engine.execute(), VMState::FAULT);

        let mut engine = ExecutionEngine::new(None);
        engine.set_limits(limits);
        engine
            .load_script(
                Script::new_relaxed(vec![OpCode::HASKEY.byte(), OpCode::RET.byte()]),
                -1,
                0,
            )
            .unwrap();
        engine
            .push(StackItem::from_byte_string(vec![0u8; 4]))
            .unwrap();
        engine.push(StackItem::from_i64(15)).unwrap();
        assert_eq!(engine.execute(), VMState::HALT);
        assert!(!engine.result_stack().peek(0).unwrap().as_bool().unwrap());
    }

    #[test]
    fn memcpy_same_buffer_overlapping_does_not_deadlock_and_matches_copy_within() {
        let mut sb = crate::ScriptBuilder::new();
        sb.emit_push_bytes(b"abcdef");
        sb.emit_instruction(OpCode::CONVERT, &[crate::StackItemType::Buffer.to_byte()]);
        sb.emit_opcode(OpCode::DUP); // [buf_result, buf_dst]
        // dst = buf, dst_offset = 2, src = buf (same Buffer!), src_offset = 0, count = 4
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::OVER);
        sb.emit_push_int(0);
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::MEMCPY);
        sb.emit_opcode(OpCode::RET);

        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new_relaxed(sb.to_array()), 1, 0)
            .unwrap();
        assert_eq!(engine.execute(), VMState::HALT);
        assert_eq!(
            engine.result_stack().peek(0).unwrap().as_bytes().unwrap(),
            b"ababcd"
        );
    }
}
