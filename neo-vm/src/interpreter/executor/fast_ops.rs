//! Fast inline scalar paths for `neo-vm::interpreter` hot opcodes.
//!
//! Each helper validates all preconditions (operand bounds, stack depth,
//! inline `i64` / `Boolean` / `Null` operands, checked overflow) before mutating
//! state, returning `Some(advance)` on hit or `None` so the canonical executor
//! handles `BigInteger`, `ByteString`, compound types, or faults identically.

use super::super::opcodes::*;
use super::super::runtime_types::StackValue;
use alloc::vec::Vec;

#[inline(always)]
pub(super) fn try_fast_push(
    opcode: u8,
    script: &[u8],
    ip: usize,
    stack: &mut Vec<StackValue>,
) -> Option<usize> {
    if (PUSH0..=PUSH16).contains(&opcode) {
        stack.push(StackValue::Integer(i64::from(opcode - PUSH0)));
        return Some(1);
    }
    match opcode {
        PUSHM1 => {
            stack.push(StackValue::Integer(-1));
            Some(1)
        }
        PUSHT => {
            stack.push(StackValue::Boolean(true));
            Some(1)
        }
        PUSHF => {
            stack.push(StackValue::Boolean(false));
            Some(1)
        }
        PUSHNULL => {
            stack.push(StackValue::Null);
            Some(1)
        }
        PUSHINT8 => {
            let b = *script.get(ip + 1)?;
            stack.push(StackValue::Integer(i64::from(b as i8)));
            Some(2)
        }
        PUSHINT16 => {
            let bytes = script.get(ip + 1..ip + 3)?;
            let val = i16::from_le_bytes([bytes[0], bytes[1]]);
            stack.push(StackValue::Integer(i64::from(val)));
            Some(3)
        }
        PUSHINT32 => {
            let bytes = script.get(ip + 1..ip + 5)?;
            let val = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            stack.push(StackValue::Integer(i64::from(val)));
            Some(5)
        }
        _ => None,
    }
}

#[inline(always)]
pub(super) fn try_fast_stack(opcode: u8, stack: &mut Vec<StackValue>) -> bool {
    let len = stack.len();
    match opcode {
        DEPTH => {
            stack.push(StackValue::Integer(len as i64));
            true
        }
        DROP if len >= 1 => {
            stack.pop();
            true
        }
        DUP if len >= 1 && !stack[len - 1].is_compound() => {
            let item = stack[len - 1].clone();
            stack.push(item);
            true
        }
        SWAP if len >= 2 => {
            stack.swap(len - 1, len - 2);
            true
        }
        NIP if len >= 2 => {
            stack.remove(len - 2);
            true
        }
        OVER if len >= 2 && !stack[len - 2].is_compound() => {
            let item = stack[len - 2].clone();
            stack.push(item);
            true
        }
        ROT if len >= 3 => {
            stack[len - 3..len].rotate_left(1);
            true
        }
        REVERSE3 if len >= 3 => {
            stack[len - 3..len].reverse();
            true
        }
        REVERSE4 if len >= 4 => {
            stack[len - 4..len].reverse();
            true
        }
        _ => false,
    }
}

#[inline(always)]
pub(super) fn try_fast_numeric(opcode: u8, stack: &mut Vec<StackValue>) -> bool {
    let len = stack.len();
    match opcode {
        INC | DEC | NEGATE | ABS | SIGN | INVERT => {
            let Some(StackValue::Integer(v)) = stack.last() else {
                return false;
            };
            let v = *v;
            let res = match opcode {
                INC => v.checked_add(1),
                DEC => v.checked_sub(1),
                NEGATE => v.checked_neg(),
                ABS => v.checked_abs(),
                SIGN => Some(v.signum()),
                INVERT => Some(!v),
                _ => unreachable!(),
            };
            let Some(out) = res else {
                return false;
            };
            stack[len - 1] = StackValue::Integer(out);
            true
        }
        ADD | SUB | MUL | DIV | MOD | AND | OR | XOR | MIN | MAX => {
            if len < 2 {
                return false;
            }
            let (StackValue::Integer(a), StackValue::Integer(b)) =
                (&stack[len - 2], &stack[len - 1])
            else {
                return false;
            };
            let (a, b) = (*a, *b);
            let res = match opcode {
                ADD => a.checked_add(b),
                SUB => a.checked_sub(b),
                MUL => a.checked_mul(b),
                DIV => {
                    if b == 0 {
                        None
                    } else {
                        a.checked_div(b)
                    }
                }
                MOD => {
                    if b == 0 {
                        None
                    } else {
                        a.checked_rem(b)
                    }
                }
                AND => Some(a & b),
                OR => Some(a | b),
                XOR => Some(a ^ b),
                MIN => Some(a.min(b)),
                MAX => Some(a.max(b)),
                _ => unreachable!(),
            };
            let Some(out) = res else {
                return false;
            };
            stack.pop();
            stack[len - 2] = StackValue::Integer(out);
            true
        }
        NUMEQUAL | NUMNOTEQUAL | LT | LE | GT | GE => {
            if len < 2 {
                return false;
            }
            let (StackValue::Integer(a), StackValue::Integer(b)) =
                (&stack[len - 2], &stack[len - 1])
            else {
                return false;
            };
            let (a, b) = (*a, *b);
            let res = match opcode {
                NUMEQUAL => a == b,
                NUMNOTEQUAL => a != b,
                LT => a < b,
                LE => a <= b,
                GT => a > b,
                GE => a >= b,
                _ => unreachable!(),
            };
            stack.pop();
            stack[len - 2] = StackValue::Boolean(res);
            true
        }
        _ => false,
    }
}
