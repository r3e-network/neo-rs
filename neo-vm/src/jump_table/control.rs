//! `JumpTable` Control operations implementation matching C# Neo.VM.JumpTable.Control

use std::borrow::Cow;

use crate::Instruction;
use crate::OpCode;
use crate::StackItem;
use crate::VmState as VMState;
use crate::error::{VmError, VmResult};
use crate::execution_engine::ExecutionEngine;
use crate::jump_table::{JumpTable, register_jump_handlers};

/// Register all control handlers
pub fn register_handlers(jump_table: &mut JumpTable) {
    use OpCode::{
        ABORT, ABORTMSG, ASSERT, ASSERTMSG, CALL, CALL_L, CALLA, CALLT, ENDFINALLY, ENDTRY,
        ENDTRY_L, JMP, JMP_L, JMPEQ, JMPEQ_L, JMPGE, JMPGE_L, JMPGT, JMPGT_L, JMPIF, JMPIF_L,
        JMPIFNOT, JMPIFNOT_L, JMPLE, JMPLE_L, JMPLT, JMPLT_L, JMPNE, JMPNE_L, NOP, RET, SYSCALL,
        THROW, TRY, TRY_L,
    };

    register_jump_handlers![
        jump_table;
        NOP => nop,
        JMP => jmp,
        JMP_L => jmp_l,
        JMPIF => jmpif,
        JMPIF_L => jmpif_l,
        JMPIFNOT => jmpifnot,
        JMPIFNOT_L => jmpifnot_l,
        JMPEQ => jmpeq,
        JMPEQ_L => jmpeq_l,
        JMPNE => jmpne,
        JMPNE_L => jmpne_l,
        JMPGT => jmpgt,
        JMPGT_L => jmpgt_l,
        JMPGE => jmpge,
        JMPGE_L => jmpge_l,
        JMPLT => jmplt,
        JMPLT_L => jmplt_l,
        JMPLE => jmple,
        JMPLE_L => jmple_l,
        CALL => call,
        CALL_L => call_l,
        CALLA => calla,
        CALLT => callt,
        ABORT => abort,
        ABORTMSG => abortmsg,
        ASSERT => assert,
        ASSERTMSG => assertmsg,
        THROW => throw,
        TRY => r#try,
        TRY_L => try_l,
        ENDTRY => endtry,
        ENDTRY_L => endtry_l,
        ENDFINALLY => endfinally,
        RET => ret,
        SYSCALL => syscall,
    ];
}

/// NOP - No operation
#[inline]
pub fn nop(_engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    Ok(())
}

/// JMP - Jump with signed byte offset
#[inline]
pub fn jmp(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let offset = i32::from(instruction.token_i8());
    engine.execute_jump_offset(offset)
}

/// `JMP_L` - Jump with 32-bit offset
#[inline]
pub fn jmp_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let offset = instruction.token_i32();
    engine.execute_jump_offset(offset)
}

/// JMPIF - Jump if true
#[inline]
pub fn jmpif(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    if engine.pop()?.as_boolean()? {
        let offset = i32::from(instruction.token_i8());
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// `JMPIF_L` - Jump if true (32-bit)
#[inline]
pub fn jmpif_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    if engine.pop()?.as_boolean()? {
        let offset = instruction.token_i32();
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// JMPIFNOT - Jump if false
#[inline]
pub fn jmpifnot(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    if !engine.pop()?.as_boolean()? {
        let offset = i32::from(instruction.token_i8());
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// `JMPIFNOT_L` - Jump if false (32-bit)
#[inline]
pub fn jmpifnot_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    if !engine.pop()?.as_boolean()? {
        let offset = instruction.token_i32();
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// JMPEQ - Jump if equal
pub fn jmpeq(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let x2 = engine.pop()?.into_int()?;
    let x1 = engine.pop()?.into_int()?;
    if x1 == x2 {
        let offset = i32::from(instruction.token_i8());
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// `JMPEQ_L` - Jump if equal (32-bit)
pub fn jmpeq_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let x2 = engine.pop()?.into_int()?;
    let x1 = engine.pop()?.into_int()?;
    if x1 == x2 {
        let offset = instruction.token_i32();
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// JMPNE - Jump if not equal
pub fn jmpne(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let x2 = engine.pop()?.into_int()?;
    let x1 = engine.pop()?.into_int()?;
    if x1 != x2 {
        let offset = i32::from(instruction.token_i8());
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// `JMPNE_L` - Jump if not equal (32-bit)
pub fn jmpne_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let x2 = engine.pop()?.into_int()?;
    let x1 = engine.pop()?.into_int()?;
    if x1 != x2 {
        let offset = instruction.token_i32();
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// JMPGT - Jump if greater than
pub fn jmpgt(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let b = engine.pop()?;
    let a = engine.pop()?;
    let a_int = a.into_int()?;
    let b_int = b.into_int()?;
    if a_int > b_int {
        let offset = i32::from(instruction.token_i8());
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// `JMPGT_L` - Jump if greater than (32-bit)
pub fn jmpgt_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let b = engine.pop()?;
    let a = engine.pop()?;
    let a_int = a.into_int()?;
    let b_int = b.into_int()?;
    if a_int > b_int {
        let offset = instruction.token_i32();
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// JMPGE - Jump if greater or equal
pub fn jmpge(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let b = engine.pop()?;
    let a = engine.pop()?;
    let a_int = a.into_int()?;
    let b_int = b.into_int()?;
    if a_int >= b_int {
        let offset = i32::from(instruction.token_i8());
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// `JMPGE_L` - Jump if greater or equal (32-bit)
pub fn jmpge_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let b = engine.pop()?;
    let a = engine.pop()?;
    let a_int = a.into_int()?;
    let b_int = b.into_int()?;
    if a_int >= b_int {
        let offset = instruction.token_i32();
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// JMPLT - Jump if less than
pub fn jmplt(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let b = engine.pop()?;
    let a = engine.pop()?;
    let a_int = a.into_int()?;
    let b_int = b.into_int()?;
    if a_int < b_int {
        let offset = i32::from(instruction.token_i8());
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// `JMPLT_L` - Jump if less than (32-bit)
pub fn jmplt_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let b = engine.pop()?;
    let a = engine.pop()?;
    let a_int = a.into_int()?;
    let b_int = b.into_int()?;
    if a_int < b_int {
        let offset = instruction.token_i32();
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// JMPLE - Jump if less or equal
pub fn jmple(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let b = engine.pop()?;
    let a = engine.pop()?;
    let a_int = a.into_int()?;
    let b_int = b.into_int()?;
    if a_int <= b_int {
        let offset = i32::from(instruction.token_i8());
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// `JMPLE_L` - Jump if less or equal (32-bit)
pub fn jmple_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let b = engine.pop()?;
    let a = engine.pop()?;
    let a_int = a.into_int()?;
    let b_int = b.into_int()?;
    if a_int <= b_int {
        let offset = instruction.token_i32();
        engine.execute_jump_offset(offset)?;
    }
    Ok(())
}

/// CALL - Call function
pub fn call(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let offset = instruction.token_i8() as isize;
    let context = engine
        .current_context()
        .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;
    let position = context
        .instruction_pointer()
        .checked_add_signed(offset)
        .ok_or_else(|| VmError::InvalidJump(offset as i32))?;
    engine.execute_call(position)
}

/// `CALL_L` - Call function (32-bit)
pub fn call_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let offset = instruction.token_i32() as isize;
    let context = engine
        .current_context()
        .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;
    let position = context
        .instruction_pointer()
        .checked_add_signed(offset)
        .ok_or_else(|| VmError::InvalidJump(offset as i32))?;
    engine.execute_call(position)
}

/// CALLA - Call function at address from stack
pub fn calla(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let pointer = engine.pop()?.get_pointer()?;
    let current_context = engine
        .current_context()
        .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;
    let pointer_script = pointer.script_arc();
    let current_script = current_context.script_arc();
    // v3.11.3 compares scripts by hash instead of by reference, so a pointer
    // into a separate copy of the same bytecode is accepted. Bytes are
    // compared here, which differs from the HASH160 comparison only on a
    // hash collision.
    if !std::sync::Arc::ptr_eq(&pointer_script, &current_script)
        && pointer_script.as_bytes() != current_script.as_bytes()
    {
        return Err(VmError::invalid_operation_msg(
            "Pointers can't be shared between scripts".to_string(),
        ));
    }
    engine.execute_call(pointer.position())
}

/// CALLT - Call function with token
///
/// This opcode delegates to the `InteropHost`'s `on_callt` method, which is expected
/// to be implemented by `ApplicationEngine` to resolve method tokens and perform
/// cross-contract calls.
pub fn callt(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let token_id = instruction.token_u16();
    engine.invoke_callt(token_id)
}

/// ABORT - Abort execution
pub fn abort(_engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    Err(VmError::Abort)
}

/// ABORTMSG - Abort execution with message
pub fn abortmsg(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let (_, msg) = message_text(&engine.pop()?)?;
    Err(VmError::AbortMsg(msg))
}

/// ASSERT - Assert condition
pub fn assert(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    let r = engine.reference_count();
    let x = engine.pop()?.as_boolean()?;
    if !x {
        return Err(VmError::AssertFailed);
    }
    // v3.11.2: collect the pop's ref delta on the success path only
    // (`runStats.CollectRefDelta(r - engine.ReferenceCounter.Count)`); the
    // false path faults before collecting.
    engine.collect_ref_delta(r - engine.reference_count());
    Ok(())
}

/// ASSERTMSG - Assert condition with message
pub fn assertmsg(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2 AssertMsg: r = Count; msgItem = Pop(); ...; on the success path
    // collect the pops' ref delta and the message's span length. v3.11.3 reads
    // a `Null` message as zero length instead of faulting on its span.
    let r = engine.reference_count();
    let msg_item = engine.pop()?;
    let (msg_len, msg) = message_text(&msg_item)?;
    if !engine.pop()?.as_boolean()? {
        return Err(VmError::AssertFailedMsg(msg));
    }
    engine.collect_ref_delta(r - engine.reference_count());
    engine.collect_op_length(msg_len as i64);
    Ok(())
}

/// Reads the message of `ABORTMSG` / `ASSERTMSG` as C# `StackItem.GetString()`
/// does, and returns its byte length for the run statistics (zero for `Null`).
/// A byte string or buffer is decoded as strict UTF-8; any other type is an
/// invalid cast that faults the engine.
fn message_text(item: &StackItem) -> VmResult<(usize, String)> {
    let bytes: Cow<'_, [u8]> = match item {
        StackItem::Null => return Ok((0, String::new())),
        StackItem::ByteString(value) => Cow::Borrowed(value.as_slice()),
        StackItem::Buffer(buffer) => Cow::Owned(buffer.data()),
        _ => {
            return Err(VmError::invalid_type_simple(
                "Cannot convert stack item to a message string",
            ));
        }
    };
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| VmError::catchable_exception_msg("Message bytes are not valid UTF-8"))?;
    Ok((bytes.len(), text))
}

/// THROW - Throw exception
pub fn throw(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    // v3.11.2 Throw: r1 = Count; item = Pop(); r2 = Count;
    // ExecuteThrow(engine, item, out refsDelta); CollectRefDelta(r1 - r2 + refsDelta)
    let r1 = engine.reference_count();
    let ex = engine.pop()?;
    let r2 = engine.reference_count();
    let refs_delta = engine.execute_throw_counted(Some(ex))?;
    engine.collect_ref_delta(r1 - r2 + refs_delta);
    Ok(())
}

/// TRY - Begin try block
pub fn r#try(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let catch_offset = i32::from(instruction.token_i8());
    let finally_offset = i32::from(instruction.token_i8_1());
    engine.execute_try(catch_offset, finally_offset)
}

/// `TRY_L` - Begin try block (32-bit)
pub fn try_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let catch_offset = instruction.token_i32();
    let finally_offset = instruction.token_i32_1();
    engine.execute_try(catch_offset, finally_offset)
}

/// ENDTRY - End try block
pub fn endtry(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let end_offset = i32::from(instruction.token_i8());
    engine.execute_end_try(end_offset)
}

/// `ENDTRY_L` - End try block (32-bit)
pub fn endtry_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let end_offset = instruction.token_i32();
    engine.execute_end_try(end_offset)
}

/// ENDFINALLY - End finally block
pub fn endfinally(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    engine.execute_end_finally()
}

/// RET - Return from function
pub fn ret(engine: &mut ExecutionEngine, _instruction: &Instruction) -> VmResult<()> {
    if engine.invocation_stack().is_empty() {
        engine.set_state(VMState::HALT);
        return Ok(());
    }

    let context_index = engine.invocation_stack().len() - 1;
    let mut context = engine.invocation_stack_mut().remove(context_index);
    let return_to_result_stack = engine.invocation_stack().is_empty();
    let shares_caller_stack = if return_to_result_stack {
        false
    } else {
        let caller = engine
            .current_context()
            .ok_or_else(|| VmError::invalid_operation_msg("No caller context"))?;
        context.shares_evaluation_stack_with(caller)
    };

    if !shares_caller_stack {
        let rvcount = context.rvcount();
        let eval_stack_len = context.evaluation_stack().len();
        if rvcount >= 0 && eval_stack_len != rvcount as usize {
            return Err(VmError::invalid_operation_msg(format!(
                "Return value count mismatch: expected {rvcount}, but got {eval_stack_len} items on the evaluation stack"
            )));
        }

        // neo-vm v3.10.1 `Ret`: `EvaluationStack.CopyTo` does not touch the
        // reference counter, and the unloaded context's evaluation stack is
        // never cleared, so the stack references the items already hold are
        // the ones the caller/result stack entries account for.
        if return_to_result_stack {
            context
                .evaluation_stack()
                .copy_to(engine.result_stack_mut(), None)?;
        } else {
            let caller = engine
                .current_context_mut()
                .ok_or_else(|| VmError::invalid_operation_msg("No caller context"))?;
            context
                .evaluation_stack()
                .copy_to(&mut caller.evaluation_stack_mut(), None)?;
        }
    }
    engine.unload_context(&mut context)?;
    // The context is gone for good: recycle its evaluation-stack allocation
    // when nothing else aliases it. A context that shared the caller's stack
    // (CALL) reports no exclusive ownership and is left untouched.
    engine.recycle_context_stack(&mut context);

    if engine.invocation_stack().is_empty() {
        engine.set_state(VMState::HALT);
    }
    engine.is_jumping = true;

    Ok(())
}

/// SYSCALL - System call
pub fn syscall(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
    let descriptor = instruction.token_u32();
    engine.on_syscall(descriptor)
}

/// Compatibility module exposing the exception-handling ops with explicit names,
/// matching the helper layout used in the C# test suite.
pub mod exception_handling {
    use crate::Instruction;
    use crate::error::VmResult;
    use crate::execution_engine::ExecutionEngine;

    /// Executes the TRY opcode for exception handling.
    pub fn try_op(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
        super::r#try(engine, instruction)
    }

    /// Executes the TRY_L opcode (long form) for exception handling.
    pub fn try_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
        super::try_l(engine, instruction)
    }

    /// Executes the ENDTRY opcode to end a try block.
    pub fn endtry(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
        super::endtry(engine, instruction)
    }

    /// Executes the ENDTRY_L opcode (long form) to end a try block.
    pub fn endtry_l(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
        super::endtry_l(engine, instruction)
    }

    /// Executes the ENDFINALLY opcode to end a finally block.
    pub fn endfinally(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
        super::endfinally(engine, instruction)
    }

    /// Executes the THROW opcode to throw an exception.
    pub fn throw(engine: &mut ExecutionEngine, instruction: &Instruction) -> VmResult<()> {
        super::throw(engine, instruction)
    }
}

#[cfg(test)]
mod ret_reference_tests {
    use super::*;
    use crate::{Script, StackItem};

    fn cross_stack_return(item: StackItem, expected_count: usize) {
        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new_relaxed(vec![OpCode::RET.byte()]), 1, 0)
            .expect("load caller");
        engine
            .load_script(Script::new_relaxed(vec![OpCode::RET.byte()]), 1, 0)
            .expect("load callee");
        engine
            .current_context_mut()
            .expect("callee context")
            .push(item)
            .expect("push return value");
        assert_eq!(engine.reference_counter().count(), expected_count);

        ret(&mut engine, &Instruction::new(OpCode::RET, &[])).expect("cross-stack return");

        assert_eq!(engine.invocation_stack().len(), 1);
        assert_eq!(
            engine
                .current_context()
                .expect("caller context")
                .evaluation_stack()
                .len(),
            1
        );
        assert_eq!(engine.reference_counter().count(), expected_count);
    }

    #[test]
    fn cross_stack_primitive_return_is_released_exactly_once() {
        cross_stack_return(StackItem::from_int(42), 1);
    }

    #[test]
    fn cross_stack_compound_return_keeps_caller_and_child_references() {
        cross_stack_return(
            StackItem::from_array(vec![StackItem::from_int(7), StackItem::Null]),
            3,
        );
    }
}

#[cfg(test)]
mod v3_11_3_tests {
    use std::sync::Arc;

    use super::*;
    use crate::script::Script;
    use crate::stack_item::Pointer;

    /// Loads a script and pushes a pointer to a separate `Script` with the
    /// given bytecode at position 1.
    fn engine_with_pointer(script_bytes: &[u8]) -> ExecutionEngine {
        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new_relaxed(script_bytes.to_vec()), -1, 0)
            .expect("load script");
        let target = Script::new_relaxed(script_bytes.to_vec());
        engine
            .push(StackItem::Pointer(Pointer::new(Arc::new(target), 1)))
            .expect("push pointer");
        engine
    }

    /// v3.11.3 compares scripts by hash: a pointer into another copy of the
    /// same bytecode passes the `CALLA` check.
    #[test]
    fn calla_accepts_a_pointer_into_an_equal_script() {
        let mut engine = engine_with_pointer(&[OpCode::NOP.byte(), OpCode::RET.byte()]);

        calla(&mut engine, &Instruction::new(OpCode::CALLA, &[])).expect("equal scripts");

        assert_eq!(engine.invocation_stack().len(), 2);
        assert_eq!(
            engine
                .current_context()
                .expect("callee context")
                .instruction_pointer(),
            1
        );
    }

    /// neo-vm PR 620: a `Null` message is collected as zero length instead of
    /// faulting on its span; a byte string is collected as its own length.
    #[test]
    fn assertmsg_collects_the_message_span_length() {
        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new_relaxed(vec![OpCode::RET.byte()]), -1, 0)
            .expect("load script");

        for (message, expected) in [
            (StackItem::Null, 0),
            (StackItem::from_byte_string(b"reason".to_vec()), 6),
        ] {
            engine.push(StackItem::true_value()).expect("condition");
            engine.push(message).expect("message");

            assertmsg(&mut engine, &Instruction::new(OpCode::ASSERTMSG, &[])).expect("true");

            assert_eq!(engine.run_stats().length(), expected);
        }
    }

    #[test]
    fn calla_rejects_a_pointer_into_a_different_script() {
        let mut engine = engine_with_pointer(&[OpCode::NOP.byte(), OpCode::RET.byte()]);
        let other = Script::new_relaxed(vec![OpCode::RET.byte(), OpCode::RET.byte()]);
        engine
            .push(StackItem::Pointer(Pointer::new(Arc::new(other), 1)))
            .expect("push pointer");

        let error = calla(&mut engine, &Instruction::new(OpCode::CALLA, &[]))
            .expect_err("different scripts");

        assert!(
            error
                .to_string()
                .contains("Pointers can't be shared between scripts"),
            "{error}"
        );
        assert_eq!(engine.invocation_stack().len(), 1);
    }
}
