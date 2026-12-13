//! Stack operations for the Neo Virtual Machine.
//!
//! This module provides the stack operation handlers for the Neo VM.

use crate::Instruction;
use crate::OpCode;
use crate::error::VmError;
use crate::error::VmResult;
use crate::evaluation_stack::EvaluationStack;
use crate::execution_engine::ExecutionEngine;
use crate::jump_table::{JumpTable, register_jump_handlers, require_context};
use crate::stack_item::{StackItem, VmInteger};
use num_bigint::Sign;
use num_traits::ToPrimitive;

/// Registers the stack operation handlers.
pub fn register_handlers(jump_table: &mut JumpTable) {
    register_jump_handlers![
        jump_table;
        OpCode::DUP => dup,
        OpCode::SWAP => swap,
        OpCode::TUCK => tuck,
        OpCode::OVER => over,
        OpCode::PICK => pick,
        OpCode::ROT => rot,
        OpCode::DEPTH => depth,
        OpCode::DROP => drop,
        OpCode::NIP => nip,
        OpCode::XDROP => xdrop,
        OpCode::CLEAR => clear,
        OpCode::ROLL => roll,
        OpCode::REVERSE3 => reverse3,
        OpCode::REVERSE4 => reverse4,
        OpCode::REVERSEN => reversen,
    ];
}

/// Implements the DUP operation.
#[inline]
fn dup(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let context = require_context(engine)?;
    let mut stack = context.evaluation_stack_mut();
    let item = stack.peek(0)?.clone();
    stack.push(item)
}

/// Implements the SWAP operation.
#[inline]
fn swap(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // Swap in-place — no pop/push, no reference counter churn.
    let context = require_context(engine)?;
    context.evaluation_stack_mut().swap(0, 1)
}

/// Implements the TUCK operation.
fn tuck(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let context = require_context(engine)?;
    let mut stack = context.evaluation_stack_mut();

    if stack.len() < 2 {
        return Err(VmError::stack_underflow_msg(0, 0));
    }

    // Insert a copy of the top item before the second-to-top item.
    // Stack [... a b] -> [... b a b] using one insert instead of 2 pops + 3 pushes.
    let top_clone = stack.peek(0)?.clone();
    stack.insert(2, top_clone)
}

/// Implements the OVER operation.
fn over(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let context = require_context(engine)?;
    let mut stack = context.evaluation_stack_mut();

    if stack.len() < 2 {
        return Err(VmError::stack_underflow_msg(0, 0));
    }

    let item = stack.peek(1)?.clone();
    stack.push(item)
}

/// Implements the ROT operation.
#[inline]
fn rot(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2: `EvaluationStack.Roll(2)` brings the third item to the top
    // without popping and pushing.
    require_context(engine)?.evaluation_stack_mut().roll(2)?;
    engine.collect_op_length(2);
    Ok(())
}

/// Implements the DEPTH operation.
fn depth(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let context = require_context(engine)?;
    let mut stack = context.evaluation_stack_mut();

    let depth = stack.len();
    let depth_item =
        i64::try_from(depth).map_or_else(|_| StackItem::from_int(depth), StackItem::from_i64);
    stack.push(depth_item)
}

/// Implements the DROP operation.
#[inline]
fn drop(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2 Drop collects the reference delta of the pop.
    let r = engine.reference_count();
    engine.pop()?;
    engine.collect_ref_delta(r - engine.reference_count());
    Ok(())
}

/// Implements the NIP operation.
fn nip(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2 Nip collects the reference delta of the removal.
    let r = engine.reference_count();
    {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();

        if stack.len() < 2 {
            return Err(VmError::stack_underflow_msg(0, 0));
        }

        stack.remove(1)?;
    }
    engine.collect_ref_delta(r - engine.reference_count());
    Ok(())
}

/// Pops the index an XDROP or PICK operand names. The stack has to hold an
/// item at that index, below the operand that named it.
#[inline]
fn pop_index(stack: &mut EvaluationStack) -> VmResult<usize> {
    let item = stack.pop()?;
    let n = match item.try_to_i64() {
        Some(v) => {
            usize::try_from(v).map_err(|_| VmError::invalid_operation_msg("Invalid index"))?
        }
        None => item
            .into_int()?
            .to_usize()
            .ok_or_else(|| VmError::invalid_operation_msg("Invalid index"))?,
    };
    if stack.len() <= n {
        return Err(VmError::stack_underflow_msg(0, 0));
    }
    Ok(n)
}

/// Implements the XDROP operation.
fn xdrop(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // XDROP: remove the item at index n from top. 2 RC ops instead of 2n+1.
    // v3.11.2 XDrop collects the reference delta and the index it removed at.
    let r = engine.reference_count();
    let n = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();
        let n = pop_index(&mut stack)?;
        stack.remove(n)?;
        n
    };
    engine.collect_ref_delta(r - engine.reference_count());
    engine.collect_op_length(n as i64);
    Ok(())
}

/// Implements the CLEAR operation.
fn clear(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // Clear the stack, collecting the released references and the old depth
    // the way v3.11.2 Clear does.
    let r = engine.reference_count();
    let length = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();
        let length = stack.len() as i64;
        stack.clear();
        length
    };
    engine.collect_ref_delta(r - engine.reference_count());
    engine.collect_op_length(length);
    Ok(())
}

/// Implements the PICK operation.
fn pick(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let context = require_context(engine)?;
    let mut stack = context.evaluation_stack_mut();
    let n = pop_index(&mut stack)?;
    let item = stack.peek(n)?.clone();
    stack.push(item)
}

/// Implements the ROLL operation.
fn roll(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2: `EvaluationStack.Roll(n)` moves the item in place without
    // popping and pushing; out-of-bounds faults come from Roll itself.
    let n = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();
        let item = stack.pop()?;
        let n = if let Some(v) = item.try_to_i64() {
            if v < 0 {
                let len = stack.len();
                return Err(VmError::invalid_operation_msg(format!(
                    "Out of stack bounds: {v}/{len}"
                )));
            }
            usize::try_from(v).map_err(|_| VmError::invalid_operation_msg("Invalid index"))?
        } else {
            let n = item.into_int()?;
            if n.sign() == Sign::Minus {
                let len = stack.len();
                return Err(VmError::invalid_operation_msg(format!(
                    "Out of stack bounds: {n}/{len}"
                )));
            }
            n.to_usize()
                .ok_or_else(|| VmError::invalid_operation_msg("Invalid index"))?
        };
        stack.roll(n)?;
        n
    };
    engine.collect_op_length(n as i64);
    Ok(())
}

/// Implements the ROLL operation before neo-vm PR #575, the jump table every
/// height below `HF_Huyao` runs (C# `Roll_Before575`).
///
/// The pre-575 `Roll` popped `n` items first, so popping the single zero off
/// a one-item stack succeeded; the in-place v3.11.2 `Roll` faults on the same
/// input because the stack is empty once the index is popped. The old silent
/// behaviour is kept for that special case and everything else delegates to
/// the current implementation, which still collects the `RunStats` length.
pub(crate) fn roll_before_575(
    engine: &mut ExecutionEngine,
    instruction: &Instruction,
) -> VmResult<()> {
    let is_single_zero = {
        let context = require_context(engine)?;
        let stack = context.evaluation_stack();
        if stack.len() == 1 {
            let item = stack.peek(0)?;
            match item {
                StackItem::Integer(VmInteger::Small(v)) => *v == 0,
                _ => item.as_integer()?.sign() == Sign::NoSign,
            }
        } else {
            false
        }
    };
    if is_single_zero {
        engine.pop()?;
        return Ok(());
    }
    roll(engine, instruction)
}

/// Implements the REVERSE3 operation.
fn reverse3(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // Get the current context
    let context = require_context(engine)?;

    context.evaluation_stack_mut().reverse(3)?;
    engine.collect_op_length(3);

    Ok(())
}

/// Implements the REVERSE4 operation.
fn reverse4(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // Get the current context
    let context = require_context(engine)?;

    context.evaluation_stack_mut().reverse(4)?;
    engine.collect_op_length(4);

    Ok(())
}

/// Implements the REVERSEN operation.
fn reversen(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let n = {
        let context = require_context(engine)?;
        let mut stack = context.evaluation_stack_mut();
        let item = stack.pop()?;
        let n = if let Some(v) = item.try_to_i64() {
            if v < 0 {
                return Err(VmError::invalid_operation_msg(format!(
                    "Reverse count out of range: {v}"
                )));
            }
            usize::try_from(v).map_err(|_| VmError::invalid_operation_msg("Invalid count"))?
        } else {
            let n = item.into_int()?;
            if n.sign() == Sign::Minus {
                return Err(VmError::invalid_operation_msg(format!(
                    "Reverse count out of range: {n}"
                )));
            }
            n.to_usize()
                .ok_or_else(|| VmError::invalid_operation_msg("Invalid count"))?
        };
        stack.reverse(n)?;
        n
    };
    engine.collect_op_length(n as i64);

    Ok(())
}

// TOALTSTACK and FROMALTSTACK removed - not in C# Neo
// These opcodes (0x4C and 0x4F) are not present in the C# implementation
