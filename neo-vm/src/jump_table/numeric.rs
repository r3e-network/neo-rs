//! Numeric operations for the Neo Virtual Machine.

use crate::error::{VmError, VmResult};
use crate::execution_engine::ExecutionEngine;
use crate::jump_table::{
    JumpTable, push_stack_value_to_stack, register_jump_handlers, require_context, semantics_error,
    value_from_stack_item,
};
use crate::semantics::{arithmetic, comparison};
use crate::stack_item::{StackItem, VmInteger};
use crate::{Instruction, OpCode, StackValue};
use num_traits::ToPrimitive;

fn unary_numeric(
    engine: &mut ExecutionEngine,
    op: fn(StackValue) -> Result<StackValue, String>,
) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let value = value_from_stack_item(stack.pop()?)?;
    let result = op(value).map_err(semantics_error)?;
    push_stack_value_to_stack(&mut stack, result)
}

fn ternary_numeric(
    engine: &mut ExecutionEngine,
    op: fn(StackValue, StackValue, StackValue) -> Result<StackValue, String>,
) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let third = value_from_stack_item(stack.pop()?)?;
    let second = value_from_stack_item(stack.pop()?)?;
    let first = value_from_stack_item(stack.pop()?)?;
    let result = op(first, second, third).map_err(semantics_error)?;
    push_stack_value_to_stack(&mut stack, result)
}

/// Registers the numeric operation handlers.
pub fn register_handlers(jump_table: &mut JumpTable) {
    register_jump_handlers![
        jump_table;
        OpCode::INC => inc,
        OpCode::DEC => dec,
        OpCode::SIGN => sign,
        OpCode::NEGATE => negate,
        OpCode::ABS => abs,
        OpCode::SQRT => sqrt,
        OpCode::NOT => not,
        OpCode::NZ => nz,
        OpCode::ADD => add,
        OpCode::SUB => sub,
        OpCode::MUL => mul,
        OpCode::DIV => div,
        OpCode::MOD => modulo,
        OpCode::POW => pow,
        OpCode::SHL => shl,
        OpCode::SHR => shr,
        OpCode::MIN => min,
        OpCode::MAX => max,
        OpCode::LT => lt,
        OpCode::LE => le,
        OpCode::GT => gt,
        OpCode::GE => ge,
        OpCode::NUMEQUAL => numequal,
        OpCode::NUMNOTEQUAL => numnotequal,
        OpCode::WITHIN => within,
        OpCode::BOOLAND => booland,
        OpCode::BOOLOR => boolor,
        OpCode::MODMUL => modmul,
        OpCode::MODPOW => modpow,
    ];
}

#[inline]
pub(super) fn inline_unary_i128(
    engine: &mut ExecutionEngine,
    inline_op: fn(i128) -> Option<i128>,
    fallback_op: fn(StackValue) -> Result<StackValue, String>,
) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let item = stack.pop()?;
    if let Some(v) = item.try_to_i128()
        && let Some(res) = inline_op(v)
    {
        return stack.push(StackItem::Integer(VmInteger::from_i128(res)));
    }
    let value = value_from_stack_item(item)?;
    let result = fallback_op(value).map_err(semantics_error)?;
    push_stack_value_to_stack(&mut stack, result)
}

#[inline]
pub(super) fn inline_binary_i128(
    engine: &mut ExecutionEngine,
    inline_op: fn(i128, i128) -> Option<i128>,
    fallback_op: fn(StackValue, StackValue) -> Result<StackValue, String>,
) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let right = stack.pop()?;
    let left = stack.pop()?;
    if let (Some(l), Some(r)) = (left.try_to_i128(), right.try_to_i128())
        && let Some(res) = inline_op(l, r)
    {
        return stack.push(StackItem::Integer(VmInteger::from_i128(res)));
    }
    let left = value_from_stack_item(left)?;
    let right = value_from_stack_item(right)?;
    let result = fallback_op(left, right).map_err(semantics_error)?;
    push_stack_value_to_stack(&mut stack, result)
}

fn inc(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_unary_i128(engine, |v| v.checked_add(1), arithmetic::inc_value)
}

fn dec(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_unary_i128(engine, |v| v.checked_sub(1), arithmetic::dec_value)
}

fn sign(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_unary_i128(engine, |v| Some(v.signum()), arithmetic::sign_value)
}

fn negate(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_unary_i128(engine, i128::checked_neg, arithmetic::negate_value)
}

fn abs(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_unary_i128(engine, i128::checked_abs, arithmetic::abs_value)
}

fn sqrt(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    unary_numeric(engine, arithmetic::sqrt_value)
}

fn not(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let item = stack.pop()?;
    let value = match &item {
        StackItem::Buffer(_)
        | StackItem::Pointer(_)
        | StackItem::Array(_)
        | StackItem::Struct(_)
        | StackItem::Map(_)
        | StackItem::InteropInterface(_) => StackValue::Interop(0),
        _ => value_from_stack_item(item)?,
    };
    let result = comparison::not_value(&value).map_err(semantics_error)?;
    stack.push(StackItem::from_bool(result))
}

fn nz(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let item = stack.pop()?;
    if let Some(v) = item.try_to_i128() {
        return stack.push(StackItem::from_bool(v != 0));
    }
    let value = value_from_stack_item(item)?;
    let result = comparison::nz_value(&value).map_err(semantics_error)?;
    stack.push(StackItem::from_bool(result))
}

fn add(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_binary_i128(engine, i128::checked_add, arithmetic::add_values)
}

fn sub(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_binary_i128(engine, i128::checked_sub, arithmetic::sub_values)
}

fn mul(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_binary_i128(engine, i128::checked_mul, arithmetic::mul_values)
}

fn div(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_binary_i128(engine, i128::checked_div, arithmetic::div_values)
}

fn modulo(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_binary_i128(engine, i128::checked_rem, arithmetic::modulo_values)
}

fn pow(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let limits = *engine.limits();
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let exponent_item = stack.pop()?;
    let exponent_i32 = match exponent_item.try_to_i64() {
        Some(v) => {
            i32::try_from(v).map_err(|_| VmError::invalid_operation_msg("Exponent too large"))?
        }
        None => exponent_item
            .as_int()?
            .to_i32()
            .ok_or_else(|| VmError::invalid_operation_msg("Exponent too large"))?,
    };
    limits
        .assert_shift(exponent_i32)
        .map_err(VmError::invalid_operation_msg)?;
    let base = value_from_stack_item(stack.pop()?)?;
    let exponent = value_from_stack_item(exponent_item)?;
    let result = arithmetic::pow_values_with_max_shift(base, exponent, limits.max_shift)
        .map_err(semantics_error)?;
    push_stack_value_to_stack(&mut stack, result)
}

fn shl(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let op = if engine.limits().zero_shift_converts_to_integer {
        arithmetic::shl_value_with_max_shift
    } else {
        arithmetic::shl_value_pre_gorgon_with_max_shift
    };
    shift(engine, op, "Shift amount too large")
}

fn shr(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let op = if engine.limits().zero_shift_converts_to_integer {
        arithmetic::shr_value_with_max_shift
    } else {
        arithmetic::shr_value_pre_gorgon_with_max_shift
    };
    shift(engine, op, "Shift amount too large")
}

fn shift(
    engine: &mut ExecutionEngine,
    op: fn(StackValue, i64, i64) -> Result<StackValue, String>,
    overflow_message: &'static str,
) -> VmResult<()> {
    let limits = *engine.limits();
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let shift_item = stack.pop()?;
    let shift_i32 = match shift_item.try_to_i64() {
        Some(v) => {
            i32::try_from(v).map_err(|_| VmError::invalid_operation_msg(overflow_message))?
        }
        None => shift_item
            .as_int()?
            .to_i32()
            .ok_or_else(|| VmError::invalid_operation_msg(overflow_message))?,
    };
    limits
        .assert_shift(shift_i32)
        .map_err(VmError::invalid_operation_msg)?;
    if shift_i32 == 0 && !limits.zero_shift_converts_to_integer {
        return Ok(());
    }
    let value = value_from_stack_item(stack.pop()?)?;
    let result =
        op(value, i64::from(shift_i32), i64::from(limits.max_shift)).map_err(semantics_error)?;
    push_stack_value_to_stack(&mut stack, result)
}

fn min(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_binary_i128(engine, |a, b| Some(a.min(b)), arithmetic::min_values)
}

fn max(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    inline_binary_i128(engine, |a, b| Some(a.max(b)), arithmetic::max_values)
}

fn within(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let upper_item = stack.pop()?;
    let lower_item = stack.pop()?;
    let value_item = stack.pop()?;
    if let (Some(v), Some(lo), Some(hi)) = (
        value_item.try_to_i128(),
        lower_item.try_to_i128(),
        upper_item.try_to_i128(),
    ) {
        return stack.push(StackItem::from_bool(lo <= v && v < hi));
    }
    let upper = value_from_stack_item(upper_item)?;
    let lower = value_from_stack_item(lower_item)?;
    let value = value_from_stack_item(value_item)?;
    let result = arithmetic::within_values(value, lower, upper).map_err(semantics_error)?;
    stack.push(StackItem::from_bool(result))
}

#[inline]
fn compare_with_null(
    engine: &mut ExecutionEngine,
    null_null: bool,
    null_other: bool,
    other_null: bool,
    small_cmp: fn(i128, i128) -> bool,
    op: fn(&StackValue, &StackValue) -> Result<bool, String>,
) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    if stack.len() < 2 {
        return Err(VmError::insufficient_stack_items_msg(0, 0));
    }
    let right = stack.pop()?;
    let left = stack.pop()?;

    let result = match (&left, &right) {
        (StackItem::Integer(l), StackItem::Integer(r)) => match (l.to_i128(), r.to_i128()) {
            (Some(lv), Some(rv)) => small_cmp(lv, rv),
            _ => {
                let left = value_from_stack_item(left)?;
                let right = value_from_stack_item(right)?;
                op(&left, &right).map_err(semantics_error)?
            }
        },
        (StackItem::Null, StackItem::Null) => null_null,
        (StackItem::Null, _) => null_other,
        (_, StackItem::Null) => other_null,
        _ => {
            let left = value_from_stack_item(left)?;
            let right = value_from_stack_item(right)?;
            op(&left, &right).map_err(semantics_error)?
        }
    };
    stack.push(StackItem::from_bool(result))
}

#[inline]
fn lt(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    compare_with_null(
        engine,
        false,
        false,
        false,
        |a, b| a < b,
        comparison::less_than_values,
    )
}

#[inline]
fn le(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    compare_with_null(
        engine,
        false,
        false,
        false,
        |a, b| a <= b,
        comparison::less_or_equal_values,
    )
}

#[inline]
fn gt(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    compare_with_null(
        engine,
        false,
        false,
        false,
        |a, b| a > b,
        comparison::greater_than_values,
    )
}

#[inline]
fn ge(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    compare_with_null(
        engine,
        false,
        false,
        false,
        |a, b| a >= b,
        comparison::greater_or_equal_values,
    )
}

fn numequal(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    numeric_equality(engine, |a, b| a == b, comparison::num_equal_values)
}

fn numnotequal(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    numeric_equality(engine, |a, b| a != b, comparison::num_not_equal_values)
}

fn numeric_equality(
    engine: &mut ExecutionEngine,
    small_cmp: fn(i128, i128) -> bool,
    op: fn(&StackValue, &StackValue) -> Result<bool, String>,
) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let right = stack.pop()?;
    let left = stack.pop()?;

    let result = match (&left, &right) {
        (StackItem::Integer(l), StackItem::Integer(r)) => match (l.to_i128(), r.to_i128()) {
            (Some(lv), Some(rv)) => small_cmp(lv, rv),
            _ => {
                let left = value_from_stack_item(left)?;
                let right = value_from_stack_item(right)?;
                op(&left, &right).map_err(semantics_error)?
            }
        },
        _ => {
            let left = value_from_stack_item(left)?;
            let right = value_from_stack_item(right)?;
            op(&left, &right).map_err(semantics_error)?
        }
    };
    stack.push(StackItem::from_bool(result))
}

fn booland(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let right = stack.pop()?.as_bool()?;
    let left = stack.pop()?.as_bool()?;
    stack.push(StackItem::from_bool(comparison::bool_and(left, right)))
}

fn boolor(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    let ctx = require_context(engine)?;
    let mut stack = ctx.evaluation_stack_mut();
    let right = stack.pop()?.as_bool()?;
    let left = stack.pop()?.as_bool()?;
    stack.push(StackItem::from_bool(comparison::bool_or(left, right)))
}

fn modmul(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    ternary_numeric(engine, arithmetic::modmul_values)
}

fn modpow(engine: &mut ExecutionEngine, _: &Instruction) -> VmResult<()> {
    ternary_numeric(engine, arithmetic::modpow_values)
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

    fn run_bool(
        left: StackItem,
        right: StackItem,
        opcode: OpCode,
        op: fn(&mut ExecutionEngine, &Instruction) -> VmResult<()>,
    ) -> bool {
        let mut engine = engine_with_stack(vec![left, right]);
        op(&mut engine, &instruction(opcode)).expect("comparison succeeds");
        pop(&mut engine).as_bool().expect("boolean result")
    }

    #[test]
    fn add_rejects_buffer_operand() {
        let mut engine = engine_with_stack(vec![
            StackItem::from_buffer(vec![0x02]),
            StackItem::from_i64(3),
        ]);

        assert!(add(&mut engine, &instruction(OpCode::ADD)).is_err());
    }

    #[test]
    fn ordered_comparisons_reject_null_operands() {
        // C# JumpTable.Numeric: LT/LE/GT/GE push false whenever either
        // operand is Null. This applies to Null/Null as well.
        for (left, right) in [
            (StackItem::Null, StackItem::from_i64(1)),
            (StackItem::from_i64(1), StackItem::Null),
            (StackItem::Null, StackItem::Null),
        ] {
            assert!(!run_bool(left.clone(), right.clone(), OpCode::LT, lt));
            assert!(!run_bool(left.clone(), right.clone(), OpCode::LE, le));
            assert!(!run_bool(left.clone(), right.clone(), OpCode::GT, gt));
            assert!(!run_bool(left, right, OpCode::GE, ge));
        }
    }

    #[test]
    fn numeric_equality_rejects_null() {
        for (op, func) in [
            (
                OpCode::NUMEQUAL,
                numequal as fn(&mut ExecutionEngine, &Instruction) -> VmResult<()>,
            ),
            (
                OpCode::NUMNOTEQUAL,
                numnotequal as fn(&mut ExecutionEngine, &Instruction) -> VmResult<()>,
            ),
        ] {
            for (left, right) in [
                (StackItem::Null, StackItem::Null),
                (StackItem::Null, StackItem::from_i64(0)),
                (StackItem::from_i64(0), StackItem::Null),
            ] {
                let mut engine = engine_with_stack(vec![left, right]);
                assert!(func(&mut engine, &instruction(op)).is_err());
            }
        }
    }

    #[test]
    fn modpow_supports_modular_inverse() {
        let mut engine = engine_with_stack(vec![
            StackItem::from_i64(3),
            StackItem::from_i64(-1),
            StackItem::from_i64(11),
        ]);

        modpow(&mut engine, &instruction(OpCode::MODPOW)).expect("MODPOW succeeds");

        assert_eq!(pop(&mut engine).as_int().unwrap(), BigInt::from(4));
    }

    #[test]
    fn shift_rejects_values_above_engine_limit() {
        let mut engine = engine_with_stack(vec![StackItem::from_i64(1), StackItem::from_i64(257)]);

        assert!(shl(&mut engine, &instruction(OpCode::SHL)).is_err());
    }

    #[test]
    fn small_i64_fast_paths_promote_to_bigint_on_overflow() {
        let mut inc_engine = engine_with_stack(vec![StackItem::from_i64(i64::MAX)]);
        inc(&mut inc_engine, &instruction(OpCode::INC)).unwrap();
        let inc_item = pop(&mut inc_engine);
        assert!(matches!(&inc_item, StackItem::Integer(i) if i.is_medium()));
        assert_eq!(inc_item.as_int().unwrap(), BigInt::from(i64::MAX) + 1);

        let mut dec_engine = engine_with_stack(vec![StackItem::from_i64(i64::MIN)]);
        dec(&mut dec_engine, &instruction(OpCode::DEC)).unwrap();
        let dec_item = pop(&mut dec_engine);
        assert!(matches!(&dec_item, StackItem::Integer(i) if i.is_medium()));
        assert_eq!(dec_item.as_int().unwrap(), BigInt::from(i64::MIN) - 1);

        let mut mul_engine =
            engine_with_stack(vec![StackItem::from_i64(i64::MAX), StackItem::from_i64(2)]);
        mul(&mut mul_engine, &instruction(OpCode::MUL)).unwrap();
        let mul_item = pop(&mut mul_engine);
        assert!(matches!(&mul_item, StackItem::Integer(i) if i.is_medium()));
        assert_eq!(mul_item.as_int().unwrap(), BigInt::from(i64::MAX) * 2);

        // Overflowing i128 promotes seamlessly to `Large(Box<BigInt>)`.
        let mut wide_mul = engine_with_stack(vec![
            StackItem::Integer(VmInteger::from_i128(i128::MAX)),
            StackItem::from_i64(2),
        ]);
        mul(&mut wide_mul, &instruction(OpCode::MUL)).unwrap();
        let wide_item = pop(&mut wide_mul);
        assert!(matches!(&wide_item, StackItem::Integer(i) if i.is_large()));
        assert_eq!(wide_item.as_int().unwrap(), BigInt::from(i128::MAX) * 2);

        // Division by zero and `i128::MIN / -1` preserve exact NeoVM semantics.
        let mut div_zero = engine_with_stack(vec![
            StackItem::Integer(VmInteger::from_i128(i128::MAX)),
            StackItem::from_i64(0),
        ]);
        assert!(div(&mut div_zero, &instruction(OpCode::DIV)).is_err());

        let mut div_min = engine_with_stack(vec![
            StackItem::Integer(VmInteger::from_i128(i128::MIN)),
            StackItem::from_i64(-1),
        ]);
        div(&mut div_min, &instruction(OpCode::DIV)).unwrap();
        assert_eq!(
            pop(&mut div_min).as_int().unwrap(),
            -BigInt::from(i128::MIN)
        );

        assert!(run_bool(
            StackItem::Integer(VmInteger::from_i128(i128::MIN)),
            StackItem::Integer(VmInteger::from_i128(i128::MAX)),
            OpCode::LT,
            lt
        ));
        assert!(run_bool(
            StackItem::Integer(VmInteger::from_i128(i128::from(i64::MAX) + 1)),
            StackItem::Integer(VmInteger::from_i128(i128::from(i64::MAX) + 1)),
            OpCode::NUMEQUAL,
            numequal
        ));

        assert!(run_bool(
            StackItem::from_i64(-5),
            StackItem::from_i64(10),
            OpCode::LT,
            lt
        ));
        assert!(run_bool(
            StackItem::from_i64(10),
            StackItem::from_i64(10),
            OpCode::NUMEQUAL,
            numequal
        ));
    }

    #[test]
    fn not_and_buffer_coercions_match_csharp_neovm() {
        #[derive(Debug)]
        struct DummyInterop;
        impl crate::stack_item::InteropInterface for DummyInterop {
            fn interface_type(&self) -> &str {
                "Dummy"
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let mut engine = ExecutionEngine::new(None);
        engine
            .load_script(Script::new_relaxed(vec![OpCode::RET.byte()]), -1, 0)
            .expect("script");

        // NEWBUFFER(1) / NEWBUFFER(33) / InteropInterface: NOT yields false cleanly.
        for item in [
            StackItem::from_buffer(vec![0u8; 1]),
            StackItem::from_buffer(vec![0u8; 33]),
            StackItem::from_interface(DummyInterop),
        ] {
            engine.push(item).expect("push");
            not(&mut engine, &instruction(OpCode::NOT)).expect("NOT");
            assert_eq!(pop(&mut engine), StackItem::Boolean(false));
        }

        // ADD / NZ reject Buffer, whereas CONVERT(Buffer -> Integer) succeeds.
        engine
            .push(StackItem::from_buffer(vec![1]))
            .expect("push buf");
        engine.push(StackItem::from_i64(1)).expect("push int");
        assert!(add(&mut engine, &instruction(OpCode::ADD)).is_err());

        let mut nz_engine = engine_with_stack(vec![StackItem::from_buffer(vec![1])]);
        assert!(nz(&mut nz_engine, &instruction(OpCode::NZ)).is_err());

        let converted = StackItem::from_buffer(vec![5])
            .convert_to(crate::StackItemType::Integer)
            .expect("CONVERT Buffer -> Integer must succeed");
        assert_eq!(converted.as_int().unwrap(), BigInt::from(5));
    }

    #[test]
    fn pre_gorgon_zero_shift_does_not_require_value_operand() {
        let mut engine = ExecutionEngine::new(None);
        let limits = crate::ExecutionEngineLimits {
            zero_shift_converts_to_integer: false,
            ..crate::ExecutionEngineLimits::default()
        };
        engine.set_limits(limits);
        engine
            .load_script(Script::new_relaxed(vec![OpCode::RET.byte()]), -1, 0)
            .expect("script");
        engine.push(StackItem::from_i64(0)).expect("push shift");
        shl(&mut engine, &instruction(OpCode::SHL)).expect("pre-Gorgon SHL with 0 shift");
        assert!(
            engine
                .current_context()
                .unwrap()
                .evaluation_stack()
                .is_empty()
        );
    }

    #[test]
    fn small_i64_boundary_fallbacks_preserve_bigint_semantics() {
        let mut engine = engine_with_stack(vec![StackItem::from_i64(i64::MAX)]);
        inc(&mut engine, &instruction(OpCode::INC)).expect("inc MAX");
        assert_eq!(
            pop(&mut engine).as_int().unwrap(),
            BigInt::from(i64::MAX) + 1
        );

        let mut engine = engine_with_stack(vec![StackItem::from_i64(i64::MIN)]);
        dec(&mut engine, &instruction(OpCode::DEC)).expect("dec MIN");
        assert_eq!(
            pop(&mut engine).as_int().unwrap(),
            BigInt::from(i64::MIN) - 1
        );

        let mut engine = engine_with_stack(vec![StackItem::from_i64(i64::MIN)]);
        negate(&mut engine, &instruction(OpCode::NEGATE)).expect("negate MIN");
        assert_eq!(pop(&mut engine).as_int().unwrap(), -BigInt::from(i64::MIN));

        let mut engine = engine_with_stack(vec![StackItem::from_i64(i64::MIN)]);
        abs(&mut engine, &instruction(OpCode::ABS)).expect("abs MIN");
        assert_eq!(pop(&mut engine).as_int().unwrap(), -BigInt::from(i64::MIN));

        let mut engine =
            engine_with_stack(vec![StackItem::from_i64(i64::MIN), StackItem::from_i64(-1)]);
        div(&mut engine, &instruction(OpCode::DIV)).expect("MIN / -1");
        assert_eq!(pop(&mut engine).as_int().unwrap(), -BigInt::from(i64::MIN));

        let mut engine =
            engine_with_stack(vec![StackItem::from_i64(i64::MIN), StackItem::from_i64(-1)]);
        modulo(&mut engine, &instruction(OpCode::MOD)).expect("MIN % -1");
        assert_eq!(pop(&mut engine).as_int().unwrap(), BigInt::from(0));

        let mut engine = engine_with_stack(vec![
            StackItem::from_i64(5),
            StackItem::from_i64(5),
            StackItem::from_i64(10),
        ]);
        within(&mut engine, &instruction(OpCode::WITHIN)).expect("within lower");
        assert_eq!(pop(&mut engine), StackItem::Boolean(true));

        let mut engine = engine_with_stack(vec![
            StackItem::from_i64(10),
            StackItem::from_i64(5),
            StackItem::from_i64(10),
        ]);
        within(&mut engine, &instruction(OpCode::WITHIN)).expect("within upper exclusive");
        assert_eq!(pop(&mut engine), StackItem::Boolean(false));
    }

    #[test]
    fn pow_and_shifts_respect_custom_max_shift_and_pow_checks_exponent_first() {
        use crate::ExecutionEngineLimits;
        use crate::stack_item::Array;

        let custom = ExecutionEngineLimits {
            max_shift: 512,
            ..Default::default()
        };

        let mut pow_engine = ExecutionEngine::new_with_limits(
            None,
            crate::reference_counter::ReferenceCounter::new(),
            custom,
        );
        let ctx = pow_engine
            .load_script(
                crate::Script::new_from_bytes(vec![OpCode::RET.byte()]),
                -1,
                0,
            )
            .unwrap();
        {
            let mut stack = ctx.evaluation_stack_mut();
            stack.push(StackItem::from_i64(1)).unwrap();
            stack.push(StackItem::from_i64(300)).unwrap();
        }
        pow(&mut pow_engine, &instruction(OpCode::POW)).expect("1^300 under max_shift=512");
        assert_eq!(pop(&mut pow_engine), StackItem::from_i64(1));

        let mut shl_engine = ExecutionEngine::new_with_limits(
            None,
            crate::reference_counter::ReferenceCounter::new(),
            custom,
        );
        let ctx = shl_engine
            .load_script(
                crate::Script::new_from_bytes(vec![OpCode::RET.byte()]),
                -1,
                0,
            )
            .unwrap();
        {
            let mut stack = ctx.evaluation_stack_mut();
            stack.push(StackItem::from_i64(0)).unwrap();
            stack.push(StackItem::from_i64(300)).unwrap();
        }
        shl(&mut shl_engine, &instruction(OpCode::SHL)).expect("0<<300 under max_shift=512");
        assert_eq!(pop(&mut shl_engine), StackItem::from_i64(0));

        // C# Pop order: POW pops exponent and validates shift BEFORE popping base.
        let mut order_engine = engine_with_stack(vec![
            StackItem::Array(Array::new(Vec::new())),
            StackItem::from_i64(-1),
        ]);
        let err = pow(&mut order_engine, &instruction(OpCode::POW))
            .expect_err("negative shift should fault before base conversion");
        assert!(err.to_string().contains("Invalid shift value"));
        assert_eq!(
            order_engine
                .current_context()
                .unwrap()
                .evaluation_stack()
                .len(),
            1
        );
    }
}
