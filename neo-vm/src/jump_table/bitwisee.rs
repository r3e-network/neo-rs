//! Bitwise operations for the Neo Virtual Machine.

use crate::error::{VmError, VmResult};
use crate::execution_engine::ExecutionEngine;
use crate::jump_table::{
    JumpTable, binary_op, push_stack_value, register_jump_handlers, require_context,
    semantics_error, value_from_stack_item,
};
use crate::semantics::arithmetic;
use crate::stack_item::StackItem;
use crate::{Instruction, OpCode};

/// Registers the bitwise operation handlers.
pub fn register_handlers(jump_table: &mut JumpTable) {
    register_jump_handlers![
        jump_table;
        OpCode::INVERT => invert,
        OpCode::AND => and,
        OpCode::OR => or,
        OpCode::XOR => xor,
        OpCode::EQUAL => equal,
        OpCode::NOTEQUAL => not_equal,
    ];
}

fn invert(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let value = value_from_stack_item(ctx.pop()?)?;
    let result = arithmetic::invert_value(value).map_err(semantics_error)?;
    push_stack_value(ctx, result)
}

fn and(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    binary_op(engine, arithmetic::bitwise_and_values)
}

fn or(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    binary_op(engine, arithmetic::bitwise_or_values)
}

fn xor(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    binary_op(engine, arithmetic::bitwise_xor_values)
}

#[inline]
fn compare_equality(engine: &mut ExecutionEngine, negate: bool, pointer_ref: bool) -> VmResult<()> {
    let limits = *engine.limits();
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    if stack.len() < 2 {
        return Err(VmError::insufficient_stack_items(2, stack.len()));
    }
    let right = stack.pop()?;
    let left = stack.pop()?;
    let equal = if pointer_ref {
        left.equals_with_limits_pointer_ref(&right, &limits)?
    } else {
        left.equals_with_limits(&right, &limits)?
    };
    stack.push(StackItem::from_bool(if negate { !equal } else { equal }))
}

fn equal(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    compare_equality(engine, false, false)
}

fn not_equal(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    compare_equality(engine, true, false)
}

pub(crate) fn equal_before_huyao(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    compare_equality(engine, false, true)
}

pub(crate) fn not_equal_before_huyao(
    engine: &mut ExecutionEngine,
    _: &Instruction,
) -> VmResult<()> {
    compare_equality(engine, true, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::Script;
    use num_bigint::BigInt;

    fn engine_with_stack(items: Vec<StackItem>) -> ExecutionEngine {
        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new_relaxed(vec![OpCode::RET.byte()]), -1, 0)
            .expect("load test script");

        let ctx = engine.current_context_mut().expect("current context");
        for item in items {
            ctx.push(item).expect("push test item");
        }

        engine
    }

    fn instruction(opcode: OpCode) -> Instruction {
        Instruction::new(opcode, &[])
    }

    fn pop(engine: &mut ExecutionEngine) -> StackItem {
        engine
            .current_context_mut()
            .expect("current context")
            .pop()
            .expect("result item")
    }

    #[test]
    fn and_rejects_buffer_operand() {
        let mut engine = engine_with_stack(vec![
            StackItem::from_buffer(vec![0xff]),
            StackItem::from_byte_string(vec![0x00, 0x80]),
        ]);

        assert!(and(&mut engine, &instruction(OpCode::AND)).is_err());
    }

    #[test]
    fn xor_uses_signed_extension_for_mixed_width_operands() {
        let mut engine = engine_with_stack(vec![
            StackItem::from_byte_string(vec![0xff]),
            StackItem::from_byte_string(vec![0x00, 0x80]),
        ]);

        xor(&mut engine, &instruction(OpCode::XOR)).expect("XOR succeeds");

        assert_eq!(pop(&mut engine).as_int().unwrap(), BigInt::from(32767));
    }

    #[test]
    fn equal_does_not_coerce_buffer_to_byte_string() {
        let mut engine = engine_with_stack(vec![
            StackItem::from_buffer(vec![0x01]),
            StackItem::from_byte_string(vec![0x01]),
        ]);

        equal(&mut engine, &instruction(OpCode::EQUAL)).expect("EQUAL succeeds");

        assert!(!pop(&mut engine).as_bool().unwrap());
    }

    #[test]
    fn equal_and_not_equal_before_huyao_compare_pointer_script_by_identity() {
        use crate::stack_item::{Pointer, Struct};
        use std::sync::Arc;

        let script_a = Arc::new(Script::new_relaxed(vec![OpCode::RET.byte()]));
        let script_b = Arc::new(Script::new_relaxed(vec![OpCode::RET.byte()]));
        let ptr_a = StackItem::Pointer(Pointer::new(Arc::clone(&script_a), 0));
        let ptr_b = StackItem::Pointer(Pointer::new(Arc::clone(&script_b), 0));

        // Direct pointers from separate Script instances: false pre-Huyao, true post-Huyao.
        let mut engine = engine_with_stack(vec![ptr_a.clone(), ptr_b.clone()]);
        equal_before_huyao(&mut engine, &instruction(OpCode::EQUAL)).unwrap();
        assert!(!pop(&mut engine).as_bool().unwrap());

        let mut engine = engine_with_stack(vec![ptr_a.clone(), ptr_b.clone()]);
        not_equal_before_huyao(&mut engine, &instruction(OpCode::NOTEQUAL)).unwrap();
        assert!(pop(&mut engine).as_bool().unwrap());

        let mut engine = engine_with_stack(vec![ptr_a.clone(), ptr_b.clone()]);
        equal(&mut engine, &instruction(OpCode::EQUAL)).unwrap();
        assert!(pop(&mut engine).as_bool().unwrap());

        // Inside distinct Structs: false pre-Huyao, true post-Huyao.
        let s_a = StackItem::Struct(Struct::new(vec![ptr_a]));
        let s_b = StackItem::Struct(Struct::new(vec![ptr_b]));
        let mut engine = engine_with_stack(vec![s_a.clone(), s_b.clone()]);
        equal_before_huyao(&mut engine, &instruction(OpCode::EQUAL)).unwrap();
        assert!(!pop(&mut engine).as_bool().unwrap());

        let mut engine = engine_with_stack(vec![s_a, s_b]);
        equal(&mut engine, &instruction(OpCode::EQUAL)).unwrap();
        assert!(pop(&mut engine).as_bool().unwrap());
    }

    #[test]
    fn bitwise_small_i64_boundaries_preserve_twos_complement_semantics() {
        let mut engine = engine_with_stack(vec![StackItem::from_i64(i64::MIN)]);
        invert(&mut engine, &instruction(OpCode::INVERT)).unwrap();
        assert_eq!(pop(&mut engine).as_int().unwrap(), BigInt::from(!i64::MIN));

        let mut engine = engine_with_stack(vec![StackItem::from_i64(i64::MAX)]);
        invert(&mut engine, &instruction(OpCode::INVERT)).unwrap();
        assert_eq!(pop(&mut engine).as_int().unwrap(), BigInt::from(!i64::MAX));

        let mut engine = engine_with_stack(vec![StackItem::from_i64(-5), StackItem::from_i64(3)]);
        and(&mut engine, &instruction(OpCode::AND)).unwrap();
        assert_eq!(pop(&mut engine).as_int().unwrap(), BigInt::from(-5_i64 & 3));

        let mut engine = engine_with_stack(vec![StackItem::from_i64(-5), StackItem::from_i64(3)]);
        or(&mut engine, &instruction(OpCode::OR)).unwrap();
        assert_eq!(pop(&mut engine).as_int().unwrap(), BigInt::from(-5_i64 | 3));

        let mut engine = engine_with_stack(vec![StackItem::from_i64(-5), StackItem::from_i64(3)]);
        xor(&mut engine, &instruction(OpCode::XOR)).unwrap();
        assert_eq!(pop(&mut engine).as_int().unwrap(), BigInt::from(-5_i64 ^ 3));
    }
}
