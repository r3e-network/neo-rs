#![allow(unsafe_code)]
//! Register-cached VM burst execution loop for pure-primitive instruction runs.
//!
//! Executes contiguous runs of stack/arithmetic/slot/jump opcodes inside a single
//! `ExecutionContext` with the evaluation stack mutex held once and instruction,
//! instruction-count, reference-count delta, and femtoGAS budget state kept in
//! CPU registers. Exits cleanly before any unsupported opcode, compound
//! reference-counting transition, overflow, error condition, budget exhaustion,
//! or cross-context boundary so canonical step execution produces identical state
//! and error behavior.

use super::{Cow, ExecutionEngine, VMState};
use crate::interop_service::{FAST_GAS_SLOW_OPCODE, FastGasPlan};
use crate::stack_item::{StackItem, VmInteger};
use crate::vm::packed_script::PackedInsn;

mod op {
    use crate::OpCode;

    pub(super) const PUSHINT8: u8 = OpCode::PUSHINT8.byte();
    pub(super) const PUSHINT16: u8 = OpCode::PUSHINT16.byte();
    pub(super) const PUSHINT32: u8 = OpCode::PUSHINT32.byte();
    pub(super) const PUSHINT64: u8 = OpCode::PUSHINT64.byte();
    pub(super) const PUSHT: u8 = OpCode::PUSHT.byte();
    pub(super) const PUSHF: u8 = OpCode::PUSHF.byte();
    pub(super) const PUSHNULL: u8 = OpCode::PUSHNULL.byte();
    pub(super) const PUSHDATA1: u8 = OpCode::PUSHDATA1.byte();
    pub(super) const PUSHDATA2: u8 = OpCode::PUSHDATA2.byte();
    pub(super) const PUSHM1: u8 = OpCode::PUSHM1.byte();
    pub(super) const PUSH0: u8 = OpCode::PUSH0.byte();
    pub(super) const PUSH16: u8 = OpCode::PUSH16.byte();
    pub(super) const NOP: u8 = OpCode::NOP.byte();
    pub(super) const JMP: u8 = OpCode::JMP.byte();
    pub(super) const JMP_L: u8 = OpCode::JMP_L.byte();
    pub(super) const JMPIF: u8 = OpCode::JMPIF.byte();
    pub(super) const JMPIF_L: u8 = OpCode::JMPIF_L.byte();
    pub(super) const JMPIFNOT: u8 = OpCode::JMPIFNOT.byte();
    pub(super) const JMPIFNOT_L: u8 = OpCode::JMPIFNOT_L.byte();
    pub(super) const JMPEQ: u8 = OpCode::JMPEQ.byte();
    pub(super) const JMPEQ_L: u8 = OpCode::JMPEQ_L.byte();
    pub(super) const JMPNE: u8 = OpCode::JMPNE.byte();
    pub(super) const JMPNE_L: u8 = OpCode::JMPNE_L.byte();
    pub(super) const JMPGT: u8 = OpCode::JMPGT.byte();
    pub(super) const JMPGT_L: u8 = OpCode::JMPGT_L.byte();
    pub(super) const JMPGE: u8 = OpCode::JMPGE.byte();
    pub(super) const JMPGE_L: u8 = OpCode::JMPGE_L.byte();
    pub(super) const JMPLT: u8 = OpCode::JMPLT.byte();
    pub(super) const JMPLT_L: u8 = OpCode::JMPLT_L.byte();
    pub(super) const JMPLE: u8 = OpCode::JMPLE.byte();
    pub(super) const JMPLE_L: u8 = OpCode::JMPLE_L.byte();
    pub(super) const ASSERT: u8 = OpCode::ASSERT.byte();
    pub(super) const DEPTH: u8 = OpCode::DEPTH.byte();
    pub(super) const DROP: u8 = OpCode::DROP.byte();
    pub(super) const NIP: u8 = OpCode::NIP.byte();
    pub(super) const DUP: u8 = OpCode::DUP.byte();
    pub(super) const PICK: u8 = OpCode::PICK.byte();
    pub(super) const OVER: u8 = OpCode::OVER.byte();
    pub(super) const TUCK: u8 = OpCode::TUCK.byte();
    pub(super) const SWAP: u8 = OpCode::SWAP.byte();
    pub(super) const ROT: u8 = OpCode::ROT.byte();
    pub(super) const REVERSE3: u8 = OpCode::REVERSE3.byte();
    pub(super) const REVERSE4: u8 = OpCode::REVERSE4.byte();
    pub(super) const LDSFLD0: u8 = OpCode::LDSFLD0.byte();
    pub(super) const LDSFLD6: u8 = OpCode::LDSFLD6.byte();
    pub(super) const LDSFLD: u8 = OpCode::LDSFLD.byte();
    pub(super) const STSFLD0: u8 = OpCode::STSFLD0.byte();
    pub(super) const STSFLD6: u8 = OpCode::STSFLD6.byte();
    pub(super) const STSFLD: u8 = OpCode::STSFLD.byte();
    pub(super) const LDLOC0: u8 = OpCode::LDLOC0.byte();
    pub(super) const LDLOC6: u8 = OpCode::LDLOC6.byte();
    pub(super) const LDLOC: u8 = OpCode::LDLOC.byte();
    pub(super) const STLOC0: u8 = OpCode::STLOC0.byte();
    pub(super) const STLOC6: u8 = OpCode::STLOC6.byte();
    pub(super) const STLOC: u8 = OpCode::STLOC.byte();
    pub(super) const LDARG0: u8 = OpCode::LDARG0.byte();
    pub(super) const LDARG6: u8 = OpCode::LDARG6.byte();
    pub(super) const LDARG: u8 = OpCode::LDARG.byte();
    pub(super) const STARG0: u8 = OpCode::STARG0.byte();
    pub(super) const STARG6: u8 = OpCode::STARG6.byte();
    pub(super) const STARG: u8 = OpCode::STARG.byte();
    pub(super) const EQUAL: u8 = OpCode::EQUAL.byte();
    pub(super) const NOTEQUAL: u8 = OpCode::NOTEQUAL.byte();
    pub(super) const SIGN: u8 = OpCode::SIGN.byte();
    pub(super) const ABS: u8 = OpCode::ABS.byte();
    pub(super) const NEGATE: u8 = OpCode::NEGATE.byte();
    pub(super) const INC: u8 = OpCode::INC.byte();
    pub(super) const DEC: u8 = OpCode::DEC.byte();
    pub(super) const ADD: u8 = OpCode::ADD.byte();
    pub(super) const SUB: u8 = OpCode::SUB.byte();
    pub(super) const MUL: u8 = OpCode::MUL.byte();
    pub(super) const DIV: u8 = OpCode::DIV.byte();
    pub(super) const MOD: u8 = OpCode::MOD.byte();
    pub(super) const SHL: u8 = OpCode::SHL.byte();
    pub(super) const SHR: u8 = OpCode::SHR.byte();
    pub(super) const NOT: u8 = OpCode::NOT.byte();
    pub(super) const AND: u8 = OpCode::AND.byte();
    pub(super) const OR: u8 = OpCode::OR.byte();
    pub(super) const XOR: u8 = OpCode::XOR.byte();
    pub(super) const BOOLAND: u8 = OpCode::BOOLAND.byte();
    pub(super) const BOOLOR: u8 = OpCode::BOOLOR.byte();
    pub(super) const NZ: u8 = OpCode::NZ.byte();
    pub(super) const NUMEQUAL: u8 = OpCode::NUMEQUAL.byte();
    pub(super) const NUMNOTEQUAL: u8 = OpCode::NUMNOTEQUAL.byte();
    pub(super) const LT: u8 = OpCode::LT.byte();
    pub(super) const LE: u8 = OpCode::LE.byte();
    pub(super) const GT: u8 = OpCode::GT.byte();
    pub(super) const GE: u8 = OpCode::GE.byte();
    pub(super) const MIN: u8 = OpCode::MIN.byte();
    pub(super) const MAX: u8 = OpCode::MAX.byte();
    pub(super) const WITHIN: u8 = OpCode::WITHIN.byte();
    pub(super) const INVERT: u8 = OpCode::INVERT.byte();
    pub(super) const ISNULL: u8 = OpCode::ISNULL.byte();
    pub(super) const ISTYPE: u8 = OpCode::ISTYPE.byte();
    pub(super) const SIZE: u8 = OpCode::SIZE.byte();
    pub(super) const CAT: u8 = OpCode::CAT.byte();
    pub(super) const INITSLOT: u8 = OpCode::INITSLOT.byte();
    pub(super) const PACK: u8 = OpCode::PACK.byte();
    pub(super) const SYSCALL: u8 = OpCode::SYSCALL.byte();
}

#[inline(always)]
const fn is_compound(item: &StackItem) -> bool {
    matches!(
        item,
        StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
    )
}

#[inline(always)]
const fn fast_bool(item: &StackItem) -> Option<bool> {
    match item {
        StackItem::Boolean(b) => Some(*b),
        StackItem::Integer(i) => match i.to_i64() {
            Some(v) => Some(v != 0),
            None => Some(true),
        },
        StackItem::Null => Some(false),
        _ => None,
    }
}

#[inline(always)]
const fn fast_i64(item: &StackItem) -> Option<i64> {
    match item {
        StackItem::Integer(i) => i.to_i64(),
        _ => None,
    }
}

#[inline(always)]
const fn fast_i128(item: &StackItem) -> Option<i128> {
    match item {
        StackItem::Integer(i) => i.to_i128(),
        _ => None,
    }
}

#[inline(always)]
const fn is_trivial_drop(item: &StackItem) -> bool {
    match item {
        StackItem::Null | StackItem::Boolean(_) => true,
        StackItem::Integer(i) => i.is_inline(),
        _ => false,
    }
}

#[inline(always)]
fn fast_clone_scalar(val: &StackItem) -> StackItem {
    match val {
        StackItem::Integer(i) => match i.to_i64() {
            Some(v) => StackItem::Integer(VmInteger::small(v)),
            None => val.clone(),
        },
        StackItem::Boolean(b) => StackItem::Boolean(*b),
        StackItem::Null => StackItem::Null,
        _ => val.clone(),
    }
}

/// Pops one element from `items` without invoking `drop_in_place`.
///
/// # Safety
/// Caller must guarantee `items.len() >= 1` and `is_trivial_drop(&items[items.len() - 1])`.
#[inline(always)]
unsafe fn pop_trivial_unchecked(items: &mut Vec<StackItem>) {
    let new_len = items.len() - 1;
    // SAFETY: Caller guarantees `items.len() >= 1` and the popped item holds no heap allocation.
    unsafe { items.set_len(new_len) };
}

/// Pops two elements from `items` without running a drop loop.
///
/// # Safety
/// Caller must guarantee `items.len() >= 2` and both top elements satisfy `is_trivial_drop`.
#[inline(always)]
unsafe fn pop2_trivial_unchecked(items: &mut Vec<StackItem>) {
    let new_len = items.len() - 2;
    // SAFETY: Caller guarantees `items.len() >= 2` and both popped items hold no heap allocation.
    unsafe { items.set_len(new_len) };
}

/// Overwrites `slot` with `val` without dropping the previous value.
///
/// # Safety
/// Caller must guarantee `is_trivial_drop(slot)`.
#[inline(always)]
unsafe fn write_trivial(slot: &mut StackItem, val: StackItem) {
    // SAFETY: Caller guarantees `*slot` holds no heap allocation or drop glue.
    unsafe { std::ptr::write(slot, val) };
}

#[cold]
#[inline(never)]
fn push_scalar_cold(items: &mut Vec<StackItem>, item: StackItem) {
    items.push(item);
}

#[inline(always)]
fn eval_binary_i64(op: u8, a: i64, b: i64, max_shift: i64) -> Option<i64> {
    match op {
        op::ADD => a.checked_add(b),
        op::SUB => a.checked_sub(b),
        op::MUL => a.checked_mul(b),
        op::DIV => {
            if b == 0 {
                None
            } else {
                a.checked_div(b)
            }
        }
        op::MOD => {
            if b == 0 {
                None
            } else {
                a.checked_rem(b)
            }
        }
        op::AND => Some(a & b),
        op::OR => Some(a | b),
        op::XOR => Some(a ^ b),
        op::SHL => {
            if b > 0 && b <= 63 && b <= max_shift {
                let s = b as u32;
                let shifted = a.wrapping_shl(s);
                if shifted.wrapping_shr(s) == a {
                    Some(shifted)
                } else {
                    None
                }
            } else {
                None
            }
        }
        op::SHR => {
            if b > 0 && b <= 63 && b <= max_shift {
                Some(a.wrapping_shr(b as u32))
            } else {
                None
            }
        }
        op::MIN => Some(a.min(b)),
        op::MAX => Some(a.max(b)),
        _ => None,
    }
}

#[inline(always)]
const fn is_binary_alu_op(op: u8) -> bool {
    matches!(
        op,
        op::ADD
            | op::SUB
            | op::MUL
            | op::DIV
            | op::MOD
            | op::AND
            | op::OR
            | op::XOR
            | op::SHL
            | op::SHR
            | op::MIN
            | op::MAX
    )
}

#[inline(always)]
fn eval_unary_i128(op: u8, v: i128) -> Option<i128> {
    match op {
        op::INC => v.checked_add(1),
        op::DEC => v.checked_sub(1),
        op::NEGATE => v.checked_neg(),
        op::ABS => v.checked_abs(),
        op::SIGN => Some(v.signum()),
        op::INVERT => Some(!v),
        _ => None,
    }
}

#[inline(always)]
fn eval_binary_i128(op: u8, a: i128, b: i128, max_shift: i128) -> Option<i128> {
    match op {
        op::ADD => a.checked_add(b),
        op::SUB => a.checked_sub(b),
        op::MUL => a.checked_mul(b),
        op::DIV => {
            if b == 0 {
                None
            } else {
                a.checked_div(b)
            }
        }
        op::MOD => {
            if b == 0 {
                None
            } else {
                a.checked_rem(b)
            }
        }
        op::AND => Some(a & b),
        op::OR => Some(a | b),
        op::XOR => Some(a ^ b),
        op::SHL => {
            if b > 0 && b <= 127 && b <= max_shift {
                let s = b as u32;
                let shifted = a.wrapping_shl(s);
                if shifted.wrapping_shr(s) == a {
                    Some(shifted)
                } else {
                    None
                }
            } else {
                None
            }
        }
        op::SHR => {
            if b > 0 && b <= 127 && b <= max_shift {
                Some(a.wrapping_shr(b as u32))
            } else {
                None
            }
        }
        op::MIN => Some(a.min(b)),
        op::MAX => Some(a.max(b)),
        _ => None,
    }
}

#[inline(always)]
fn fast_scalar_equals(
    lhs: &StackItem,
    rhs: &StackItem,
    max_comparable_size: usize,
) -> Option<bool> {
    match (lhs, rhs) {
        (StackItem::Null, StackItem::Null) => Some(true),
        (StackItem::Boolean(a), StackItem::Boolean(b)) => Some(*a == *b),
        (StackItem::Integer(a), StackItem::Integer(b)) => match (a.to_i128(), b.to_i128()) {
            (Some(a), Some(b)) => Some(a == b),
            _ => None,
        },
        (StackItem::ByteString(a), StackItem::ByteString(b)) => {
            if max_comparable_size == 0
                || a.len() > max_comparable_size
                || b.len() > max_comparable_size
            {
                None
            } else {
                Some(a.content_eq(b))
            }
        }
        (
            StackItem::ByteString(a),
            StackItem::Null | StackItem::Boolean(_) | StackItem::Integer(_),
        ) => {
            if max_comparable_size == 0 || a.len() > max_comparable_size {
                None
            } else {
                Some(false)
            }
        }
        (
            StackItem::Null | StackItem::Boolean(_) | StackItem::Integer(_),
            StackItem::ByteString(_),
        ) => Some(false),
        (StackItem::Null, StackItem::Boolean(_) | StackItem::Integer(_))
        | (StackItem::Boolean(_) | StackItem::Integer(_), StackItem::Null)
        | (StackItem::Boolean(_), StackItem::Integer(_))
        | (StackItem::Integer(_), StackItem::Boolean(_)) => Some(false),
        _ => None,
    }
}

#[inline(always)]
fn packed_push_int_value(insn: PackedInsn) -> Option<i64> {
    match insn.opcode {
        op::PUSH0..=op::PUSH16 if insn.size == 1 => Some(i64::from(insn.opcode - op::PUSH0)),
        op::PUSHINT8 if insn.size == 2 => Some(i64::from(insn.imm)),
        op::PUSHINT16 if insn.size == 3 => Some(i64::from(insn.imm)),
        op::PUSHINT32 if insn.size == 5 => Some(i64::from(insn.imm)),
        _ => None,
    }
}

#[inline(always)]
fn dynamic_opcode_cost(
    plan: Option<FastGasPlan>,
    static_cost: u64,
    coeff: u64,
    remaining: u64,
) -> Option<u64> {
    match plan {
        None => Some(0),
        Some(p) if !p.use_dynamic_pricing => {
            if static_cost == FAST_GAS_SLOW_OPCODE || static_cost > remaining {
                None
            } else {
                Some(static_cost)
            }
        }
        Some(p) if p.whitelisted => Some(0),
        Some(p) => {
            let femto = u128::from(p.exec_fee_factor).checked_mul(u128::from(coeff))?;
            let femto_u64 = u64::try_from(femto).ok()?;
            (femto_u64 < FAST_GAS_SLOW_OPCODE && femto_u64 <= remaining).then_some(femto_u64)
        }
    }
}

#[inline(always)]
fn single_opcode_cost(plan: Option<FastGasPlan>, op: u8, remaining: u64) -> Option<u64> {
    match plan {
        Some(p) => {
            let c = p.opcode_femto[op as usize];
            if c == FAST_GAS_SLOW_OPCODE || c > remaining {
                None
            } else {
                Some(c)
            }
        }
        None => Some(0),
    }
}

#[inline(always)]
fn fused_cost3(
    plan: Option<FastGasPlan>,
    op1: u8,
    op2: u8,
    c0: u64,
    remaining: u64,
) -> Option<u64> {
    match plan {
        Some(p) => {
            let c1 = p.opcode_femto[op1 as usize];
            let c2 = p.opcode_femto[op2 as usize];
            if c1 == FAST_GAS_SLOW_OPCODE || c2 == FAST_GAS_SLOW_OPCODE {
                return None;
            }
            let total = c0.checked_add(c1)?.checked_add(c2)?;
            (total <= remaining).then_some(total)
        }
        None => Some(0),
    }
}

#[inline(always)]
fn fused_cost4(
    plan: Option<FastGasPlan>,
    op1: u8,
    op2: u8,
    op3: u8,
    c0: u64,
    remaining: u64,
) -> Option<u64> {
    match plan {
        Some(p) => {
            let c1 = p.opcode_femto[op1 as usize];
            let c2 = p.opcode_femto[op2 as usize];
            let c3 = p.opcode_femto[op3 as usize];
            if c1 == FAST_GAS_SLOW_OPCODE
                || c2 == FAST_GAS_SLOW_OPCODE
                || c3 == FAST_GAS_SLOW_OPCODE
            {
                return None;
            }
            let total = c0.checked_add(c1)?.checked_add(c2)?.checked_add(c3)?;
            (total <= remaining).then_some(total)
        }
        None => Some(0),
    }
}

#[inline(always)]
fn fused_cost_after<const N: usize>(
    plan: Option<FastGasPlan>,
    ops: [u8; N],
    c0: u64,
    remaining: u64,
) -> Option<u64> {
    match plan {
        Some(p) => {
            let mut total = c0;
            for op in ops {
                let c = p.opcode_femto[op as usize];
                if c == FAST_GAS_SLOW_OPCODE {
                    return None;
                }
                total = total.checked_add(c)?;
            }
            (total <= remaining).then_some(total)
        }
        None => Some(0),
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn try_fuse_push_cmp_jump(
    packed: &[PackedInsn],
    items: &mut Vec<StackItem>,
    locals: &mut Option<crate::slot::Slot>,
    ip: usize,
    step: usize,
    imm_val: i64,
    plan: Option<FastGasPlan>,
    c0: u64,
    remaining_budget: u64,
    max_instructions: u64,
    executed: u64,
    max_shift: i64,
    ref_count: &mut isize,
) -> Option<(usize, u64, u64)> {
    let ip2 = ip + step;
    if ip2 >= packed.len() || max_instructions - executed < 2 {
        return None;
    }
    // SAFETY: `ip2 < packed.len()` was just verified above.
    let i2 = unsafe { *packed.get_unchecked(ip2) };
    let jop = i2.opcode;
    if i2.size == 0 {
        return None;
    }
    // Fuse `PUSH_INT + STLOC0..=STLOC6` directly into a local slot (zero stack touch).
    if (op::STLOC0..=op::STLOC6).contains(&jop) && i2.size == 1 {
        let dst_idx = usize::from(jop - op::STLOC0);
        if let Some(slot) = locals.as_mut()
            && let Some(slot_ref) = slot.items_mut().get_mut(dst_idx)
            && is_trivial_drop(slot_ref)
            && let Some(c1) = single_opcode_cost(plan, jop, remaining_budget.saturating_sub(c0))
        {
            // SAFETY: `is_trivial_drop(slot_ref)` proved `*slot_ref` holds no heap allocation.
            unsafe { write_trivial(slot_ref, StackItem::Integer(VmInteger::small(imm_val))) };
            return Some((ip2 + 1, c0 + c1, 2));
        }
        return None;
    }
    // Fuse `PUSH_INT + binary_i64 (+ optional STLOC0..=STLOC6)`.
    if is_binary_alu_op(jop) && i2.size == 1 {
        let len = items.len();
        if len >= 1 {
            // SAFETY: `len >= 1`, so `len - 1 < len`.
            let top = unsafe { items.get_unchecked_mut(len - 1) };
            if let Some(a) = fast_i64(top)
                && let Some(res) = eval_binary_i64(jop, a, imm_val, max_shift)
            {
                let ip3 = ip2 + 1;
                if max_instructions - executed >= 3 && ip3 < packed.len() {
                    // SAFETY: `ip3 < packed.len()` was just checked.
                    let i3 = unsafe { *packed.get_unchecked(ip3) };
                    if (op::STLOC0..=op::STLOC6).contains(&i3.opcode)
                        && i3.size == 1
                        && let Some(slot) = locals.as_mut()
                        && let Some(slot_ref) = slot
                            .items_mut()
                            .get_mut(usize::from(i3.opcode - op::STLOC0))
                        && is_trivial_drop(slot_ref)
                        && let Some(total3) =
                            fused_cost3(plan, jop, i3.opcode, c0, remaining_budget)
                    {
                        // SAFETY: `fast_i64(top)` proved top is trivial drop (`len >= 1`)
                        // and `is_trivial_drop(slot_ref)` proved slot is trivial drop.
                        unsafe {
                            pop_trivial_unchecked(items);
                            write_trivial(slot_ref, StackItem::Integer(VmInteger::small(res)));
                        }
                        *ref_count -= 1;
                        return Some((ip3 + 1, total3, 3));
                    }
                }
                if let Some(c1) = single_opcode_cost(plan, jop, remaining_budget.saturating_sub(c0))
                {
                    // SAFETY: `fast_i64(top)` succeeded, so `*top` is `Small(i64)` (trivial drop).
                    unsafe { write_trivial(top, StackItem::Integer(VmInteger::small(res))) };
                    return Some((ip2 + 1, c0 + c1, 2));
                }
            }
        }
        return None;
    }
    if (op::JMPEQ..=op::JMPLE_L).contains(&jop) {
        let target = i2.jump_target()?;
        let len = items.len();
        if len == 0 {
            return None;
        }
        // SAFETY: `len >= 1`, so `len - 1 < len`.
        let x1 = fast_i64(unsafe { items.get_unchecked(len - 1) })?;
        let c1 = single_opcode_cost(plan, jop, remaining_budget.saturating_sub(c0))?;
        let take = match jop {
            op::JMPEQ | op::JMPEQ_L => x1 == imm_val,
            op::JMPNE | op::JMPNE_L => x1 != imm_val,
            op::JMPGT | op::JMPGT_L => x1 > imm_val,
            op::JMPGE | op::JMPGE_L => x1 >= imm_val,
            op::JMPLT | op::JMPLT_L => x1 < imm_val,
            op::JMPLE | op::JMPLE_L => x1 <= imm_val,
            _ => return None,
        };
        // SAFETY: `len >= 1` and `fast_i64` proved top is `Small(i64)` (trivial drop).
        unsafe { pop_trivial_unchecked(items) };
        *ref_count -= 1;
        let next_ip = if take {
            target
        } else {
            ip2 + usize::from(i2.size)
        };
        return Some((next_ip, c0 + c1, 2));
    }

    // Fuse `PUSH_INT + (NUMEQUAL|NUMNOTEQUAL|LT|LE|GT|GE) + (JMPIF|JMPIF_L|JMPIFNOT|JMPIFNOT_L)`.
    // Peak ref_count is `ref_count + 1` (already checked by the caller's PUSH guard).
    if matches!(
        jop,
        op::NUMEQUAL | op::NUMNOTEQUAL | op::LT | op::LE | op::GT | op::GE
    ) && max_instructions - executed >= 3
    {
        let ip3 = ip2 + usize::from(i2.size);
        if ip3 < packed.len() {
            // SAFETY: `ip3 < packed.len()` was just checked above.
            let i3 = unsafe { *packed.get_unchecked(ip3) };
            let branch = i3.opcode;
            let len = items.len();
            if len >= 1
                && matches!(
                    branch,
                    op::JMPIF | op::JMPIF_L | op::JMPIFNOT | op::JMPIFNOT_L
                )
                && i3.size != 0
                && let Some(target) = i3.jump_target()
                // SAFETY: `len >= 1`, so `len - 1 < len`.
                && let Some(x1) = fast_i64(unsafe { items.get_unchecked(len - 1) })
                && let Some(total) = fused_cost3(plan, jop, branch, c0, remaining_budget)
            {
                let cmp = match jop {
                    op::NUMEQUAL => x1 == imm_val,
                    op::NUMNOTEQUAL => x1 != imm_val,
                    op::LT => x1 < imm_val,
                    op::LE => x1 <= imm_val,
                    op::GT => x1 > imm_val,
                    op::GE => x1 >= imm_val,
                    _ => unreachable!(),
                };
                let jump_when_true = branch == op::JMPIF || branch == op::JMPIF_L;
                // SAFETY: `len >= 1` and `fast_i64` proved top is `Small(i64)` (trivial drop).
                unsafe { pop_trivial_unchecked(items) };
                *ref_count -= 1;
                let next_ip = if cmp == jump_when_true {
                    target
                } else {
                    ip3 + usize::from(i3.size)
                };
                return Some((next_ip, total, 3));
            }
        }
    }

    None
}

/// Pushes a scalar stack item onto `items` after updating `ref_count` and `ip`.
#[inline(always)]
fn push_scalar(
    items: &mut Vec<StackItem>,
    item: StackItem,
    ref_count: &mut isize,
    ip: &mut usize,
    step: usize,
) {
    let len = items.len();
    if len < items.capacity() {
        // SAFETY: `len < items.capacity()`, so `as_mut_ptr().add(len)` is valid
        // writable storage owned by `items`, and `set_len(len + 1)` publishes it.
        unsafe {
            items.as_mut_ptr().add(len).write(item);
            items.set_len(len + 1);
        }
    } else {
        push_scalar_cold(items, item);
    }
    *ref_count += 1;
    *ip += step;
}

impl ExecutionEngine {
    /// Executes as many consecutive fast-path instructions as possible in the
    /// active execution context without returning to host callbacks or dynamic
    /// jump-table dispatch.
    pub(crate) fn run_fast_burst<'h>(
        &mut self,
        mut host: Option<&mut (dyn crate::interop_service::InteropHost + 'h)>,
    ) {
        if self.state == VMState::HALT || self.state == VMState::FAULT {
            return;
        }
        // Preserve custom mutable JumpTables used by unit tests.
        if !matches!(self.jump_table, Cow::Borrowed(_)) {
            return;
        }

        let mut plan: Option<FastGasPlan> = match host.as_deref_mut() {
            Some(h) => match h.prepare_fast_gas(self) {
                Some(mut plan) => {
                    // Clamp below `FAST_GAS_SLOW_OPCODE` (`u64::MAX`) so the hot loop
                    // detects both slow opcodes and budget exhaustion with a single
                    // `c > remaining_budget` compare.
                    plan.budget_femto = plan.budget_femto.min(FAST_GAS_SLOW_OPCODE - 1);
                    Some(plan)
                }
                None => return,
            },
            None => None,
        };

        let limits = self.limits;
        let invocation_depth = self.invocation_stack.len();
        let has_vm_callbacks = self
            .interop_service
            .as_ref()
            .is_some_and(crate::interop_service::InteropService::has_vm_callbacks);
        let Some(context) = self.invocation_stack.last_mut() else {
            return;
        };

        let max_stack = self.limits.max_stack_size as isize;
        let max_item_size = self.limits.max_item_size as usize;
        let max_comparable_size = self.limits.max_comparable_size as usize;
        let can_equal = max_comparable_size > 0 && self.limits.max_stack_size > 0;
        let initial_ref_count = self.reference_counter.signed_count();
        let mut ref_count = initial_ref_count;
        let mut external_rc_delta: isize = 0;
        if ref_count > max_stack {
            return;
        }
        let max_shift = i64::from(self.limits.max_shift);
        let mut executed = self.instructions_executed;
        // Fold the optional execution-deadline quantum into `max_instructions` once
        // before entering the burst so neither the outer loop nor any fused inner loop
        // needs a per-instruction `Option` branch.
        let max_instructions = match self.execution_deadline {
            Some(_) => self
                .limits
                .max_instructions
                .min(executed.saturating_add(1024)),
            None => self.limits.max_instructions,
        };
        let mut spent_femto = 0u64;
        let engine_rc = &self.reference_counter;

        let new_ip = {
            let (ip_ref, script, mut eval_stack, locals, arguments, shared_states) =
                context.split_fast_mut();
            let mut static_guard: Option<parking_lot::MutexGuard<'_, Option<crate::slot::Slot>>> =
                None;
            let Some(packed) = script.packed_instructions() else {
                return;
            };
            let packed = packed.as_ref();
            let script_bytes = script.as_bytes();
            let items = eval_stack.items_mut();
            let packed_len = packed.len();
            let mut ip = *ip_ref;
            #[cfg(target_arch = "x86_64")]
            let mut rejected_back_edges: [(usize, usize); 4] = [(0, 0); 4];
            #[cfg(target_arch = "x86_64")]
            let mut rejected_len: usize = 0;

            'fast: while ip < packed_len && executed < max_instructions {
                // SAFETY: `ip < packed_len == packed.len()` is guaranteed by the loop condition.
                let insn = unsafe { *packed.get_unchecked(ip) };
                let op = insn.opcode;
                let step = usize::from(insn.size);
                if step == 0 {
                    // Covers both PACKED_INVALID (0xFF, size 0) and >=256-byte instructions.
                    break;
                }

                let (remaining_budget, static_cost, mut cost) = match plan {
                    Some(p) => {
                        let rem = p.budget_femto - spent_femto;
                        let c = p.opcode_femto[op as usize];
                        if c > rem {
                            if c == FAST_GAS_SLOW_OPCODE
                                && p.use_dynamic_pricing
                                && matches!(op, op::INITSLOT | op::PACK | op::CAT | op::SIZE)
                            {
                                (rem, c, 0)
                            } else {
                                break;
                            }
                        } else {
                            (rem, c, c)
                        }
                    }
                    None => (u64::MAX, 0, 0),
                };

                match op {
                    op::PUSH0..=op::PUSH16 => {
                        if ref_count >= max_stack {
                            break;
                        }
                        if ref_count + 2 <= max_stack
                            && max_instructions - executed >= 4
                            && ip + 3 < packed.len()
                        {
                            let i1 = packed[ip + 1];
                            let i2 = packed[ip + 2];
                            let i3 = packed[ip + 3];
                            if (op::PUSH0..=op::PUSH16).contains(&i1.opcode)
                                && i2.opcode == op::ADD
                                && i3.opcode == op::DROP
                                && step == 1
                                && i1.size == 1
                                && i2.size == 1
                                && i3.size == 1
                                && let Some(total) = fused_cost4(
                                    plan,
                                    i1.opcode,
                                    op::ADD,
                                    op::DROP,
                                    cost,
                                    remaining_budget,
                                )
                            {
                                executed += 4;
                                spent_femto += total;
                                ip += 4;
                                // Tight inner scan directly over raw `script_bytes` for consecutive
                                // `[PUSH0..=16, PUSH0..=16, ADD, DROP]` quads (all 1-byte operandless
                                // opcodes, so every 4-byte advance preserves valid instruction boundaries).
                                let uniform_quad_cost = match plan {
                                    None => Some(0u64),
                                    Some(p) => {
                                        let c_add = p.opcode_femto[op::ADD as usize];
                                        let c_drop = p.opcode_femto[op::DROP as usize];
                                        if c_add != FAST_GAS_SLOW_OPCODE
                                            && c_drop != FAST_GAS_SLOW_OPCODE
                                            && (op::PUSH0..=op::PUSH16)
                                                .all(|b| p.opcode_femto[b as usize] == cost)
                                        {
                                            cost.checked_mul(2)
                                                .and_then(|c| c.checked_add(c_add))
                                                .and_then(|c| c.checked_add(c_drop))
                                        } else {
                                            None
                                        }
                                    }
                                };
                                if let Some(quad_cost) = uniform_quad_cost {
                                    let max_by_insns = usize::try_from(
                                        max_instructions.saturating_sub(executed) / 4,
                                    )
                                    .unwrap_or(usize::MAX);
                                    let max_by_budget = match plan {
                                        Some(p) if quad_cost > 0 => usize::try_from(
                                            (p.budget_femto - spent_femto) / quad_cost,
                                        )
                                        .unwrap_or(usize::MAX),
                                        _ => usize::MAX,
                                    };
                                    let max_quads = max_by_insns.min(max_by_budget);
                                    let mut ran = 0usize;
                                    while ran < max_quads && ip + 3 < script_bytes.len() {
                                        let b0 = script_bytes[ip];
                                        let b1 = script_bytes[ip + 1];
                                        let b2 = script_bytes[ip + 2];
                                        let b3 = script_bytes[ip + 3];
                                        if (op::PUSH0..=op::PUSH16).contains(&b0)
                                            && (op::PUSH0..=op::PUSH16).contains(&b1)
                                            && b2 == op::ADD
                                            && b3 == op::DROP
                                        {
                                            ip += 4;
                                            ran += 1;
                                        } else {
                                            break;
                                        }
                                    }
                                    if ran > 0 {
                                        executed += (ran as u64) * 4;
                                        spent_femto += (ran as u64) * quad_cost;
                                    }
                                }
                                continue;
                            }
                        }
                        let imm_val = i64::from(op - op::PUSH0);
                        if let Some((next_ip, total, count)) = try_fuse_push_cmp_jump(
                            packed,
                            items,
                            locals,
                            ip,
                            step,
                            imm_val,
                            plan,
                            cost,
                            remaining_budget,
                            max_instructions,
                            executed,
                            max_shift,
                            &mut ref_count,
                        ) {
                            executed += count;
                            spent_femto += total;
                            ip = next_ip;
                            continue;
                        }
                        push_scalar(
                            items,
                            StackItem::Integer(VmInteger::small(imm_val)),
                            &mut ref_count,
                            &mut ip,
                            step,
                        );
                    }
                    op::PUSHINT8 | op::PUSHINT16 | op::PUSHINT32 => {
                        if ref_count >= max_stack {
                            break;
                        }
                        let imm_val = i64::from(insn.imm);
                        if let Some((next_ip, total, count)) = try_fuse_push_cmp_jump(
                            packed,
                            items,
                            locals,
                            ip,
                            step,
                            imm_val,
                            plan,
                            cost,
                            remaining_budget,
                            max_instructions,
                            executed,
                            max_shift,
                            &mut ref_count,
                        ) {
                            executed += count;
                            spent_femto += total;
                            ip = next_ip;
                            continue;
                        }
                        push_scalar(
                            items,
                            StackItem::Integer(VmInteger::small(imm_val)),
                            &mut ref_count,
                            &mut ip,
                            step,
                        );
                    }
                    op::PUSHINT64 => {
                        if ref_count >= max_stack || step != 9 || ip + 9 > script_bytes.len() {
                            break;
                        }
                        let Ok(bytes) = <[u8; 8]>::try_from(&script_bytes[ip + 1..ip + 9]) else {
                            break;
                        };
                        push_scalar(
                            items,
                            StackItem::Integer(VmInteger::small(i64::from_le_bytes(bytes))),
                            &mut ref_count,
                            &mut ip,
                            step,
                        );
                    }
                    op::PUSHDATA1 => {
                        if ref_count >= max_stack || step < 2 || ip + step > script_bytes.len() {
                            break;
                        }
                        let data_len = usize::from(script_bytes[ip + 1]);
                        if step != 2 + data_len || data_len > max_item_size {
                            break;
                        }
                        let item = if data_len <= crate::stack_item::VM_BYTES_INLINE_CAP {
                            StackItem::from_byte_string(&script_bytes[ip + 2..ip + step])
                        } else {
                            StackItem::ByteString(crate::stack_item::VmBytes::from_shared_slice(
                                script.shared_bytes_handle(),
                                ip + 2,
                                data_len,
                            ))
                        };
                        push_scalar(items, item, &mut ref_count, &mut ip, step);
                    }
                    op::PUSHDATA2 => {
                        if ref_count >= max_stack || step < 3 || ip + step > script_bytes.len() {
                            break;
                        }
                        let data_len = usize::from(u16::from_le_bytes([
                            script_bytes[ip + 1],
                            script_bytes[ip + 2],
                        ]));
                        if step != 3 + data_len || data_len > max_item_size {
                            break;
                        }
                        let item = if data_len <= crate::stack_item::VM_BYTES_INLINE_CAP {
                            StackItem::from_byte_string(&script_bytes[ip + 3..ip + step])
                        } else {
                            StackItem::ByteString(crate::stack_item::VmBytes::from_shared_slice(
                                script.shared_bytes_handle(),
                                ip + 3,
                                data_len,
                            ))
                        };
                        push_scalar(items, item, &mut ref_count, &mut ip, step);
                    }
                    op::PUSHM1 => {
                        if ref_count >= max_stack {
                            break;
                        }
                        push_scalar(
                            items,
                            StackItem::Integer(VmInteger::small(-1)),
                            &mut ref_count,
                            &mut ip,
                            step,
                        );
                    }
                    op::PUSHT => {
                        if ref_count >= max_stack {
                            break;
                        }
                        push_scalar(
                            items,
                            StackItem::Boolean(true),
                            &mut ref_count,
                            &mut ip,
                            step,
                        );
                    }
                    op::PUSHF => {
                        if ref_count >= max_stack {
                            break;
                        }
                        push_scalar(
                            items,
                            StackItem::Boolean(false),
                            &mut ref_count,
                            &mut ip,
                            step,
                        );
                    }
                    op::PUSHNULL => {
                        if ref_count >= max_stack {
                            break;
                        }
                        push_scalar(items, StackItem::Null, &mut ref_count, &mut ip, step);
                    }
                    op::NOP => {
                        ip += step;
                    }
                    op::JMP | op::JMP_L => {
                        let Some(target) = insn.jump_target() else {
                            break;
                        };
                        if target < ip {
                            let back_edge = ip;
                            executed += 1;
                            spent_femto += cost;
                            ip = target;
                            #[cfg(target_arch = "x86_64")]
                            if !rejected_back_edges[..rejected_len].contains(&(target, back_edge)) {
                                match super::jit_loop::try_execute_jit_loop(
                                    script,
                                    packed,
                                    script_bytes,
                                    target,
                                    back_edge,
                                    locals,
                                    plan,
                                    max_instructions,
                                    &mut executed,
                                    &mut spent_femto,
                                    ref_count,
                                    max_stack,
                                    max_shift,
                                ) {
                                    super::jit_loop::JitAttempt::Executed(next_ip) => {
                                        ip = next_ip;
                                    }
                                    super::jit_loop::JitAttempt::Unjittable => {
                                        if rejected_len < rejected_back_edges.len() {
                                            rejected_back_edges[rejected_len] = (target, back_edge);
                                            rejected_len += 1;
                                        }
                                    }
                                    super::jit_loop::JitAttempt::SkipOnce => {}
                                }
                            }
                            continue 'fast;
                        }
                        ip = target;
                    }
                    op::JMPIF | op::JMPIF_L | op::JMPIFNOT | op::JMPIFNOT_L => {
                        let Some(target) = insn.jump_target() else {
                            break;
                        };
                        let Some(cond) = items.last().and_then(fast_bool) else {
                            break;
                        };
                        items.pop();
                        ref_count -= 1;
                        let jump_when_true = op == op::JMPIF || op == op::JMPIF_L;
                        ip = if cond == jump_when_true {
                            target
                        } else {
                            ip + step
                        };
                    }
                    op::JMPEQ..=op::JMPLE_L => {
                        let Some(target) = insn.jump_target() else {
                            break;
                        };
                        let len = items.len();
                        if len < 2 {
                            break;
                        }
                        // SAFETY: `len >= 2`, so `len - 2` and `len - 1` are in bounds.
                        let (Some(x1), Some(x2)) = (unsafe {
                            (
                                fast_i64(items.get_unchecked(len - 2)),
                                fast_i64(items.get_unchecked(len - 1)),
                            )
                        }) else {
                            break;
                        };
                        let take = match op {
                            op::JMPEQ | op::JMPEQ_L => x1 == x2,
                            op::JMPNE | op::JMPNE_L => x1 != x2,
                            op::JMPGT | op::JMPGT_L => x1 > x2,
                            op::JMPGE | op::JMPGE_L => x1 >= x2,
                            op::JMPLT | op::JMPLT_L => x1 < x2,
                            op::JMPLE | op::JMPLE_L => x1 <= x2,
                            _ => break,
                        };
                        // SAFETY: `len >= 2` and both items matched `fast_i64` (trivial drop).
                        unsafe { pop2_trivial_unchecked(items) };
                        ref_count -= 2;
                        ip = if take { target } else { ip + step };
                    }
                    op::ASSERT => {
                        let Some(true) = items.last().and_then(fast_bool) else {
                            break;
                        };
                        items.pop();
                        ref_count -= 1;
                        ip += step;
                    }
                    op::LDSFLD0..=op::LDSFLD6 | op::LDSFLD => {
                        if ref_count >= max_stack {
                            break;
                        }
                        let idx = if op == op::LDSFLD {
                            insn.imm as usize
                        } else {
                            usize::from(op - op::LDSFLD0)
                        };
                        let guard = match static_guard.as_mut() {
                            Some(g) => g,
                            None => match shared_states.try_lock_static_fields() {
                                Some(g) => static_guard.insert(g),
                                None => break,
                            },
                        };
                        let Some(slot) = guard.as_mut() else {
                            break;
                        };
                        let Some(val) = slot.items_mut().get(idx) else {
                            break;
                        };
                        if is_compound(val) {
                            break;
                        }
                        push_scalar(items, val.clone(), &mut ref_count, &mut ip, step);
                    }
                    op::STSFLD0..=op::STSFLD6 | op::STSFLD => {
                        let idx = if op == op::STSFLD {
                            insn.imm as usize
                        } else {
                            usize::from(op - op::STSFLD0)
                        };
                        let guard = match static_guard.as_mut() {
                            Some(g) => g,
                            None => match shared_states.try_lock_static_fields() {
                                Some(g) => static_guard.insert(g),
                                None => break,
                            },
                        };
                        let Some(slot) = guard.as_mut() else {
                            break;
                        };
                        let Some(slot_ref) = slot.items_mut().get_mut(idx) else {
                            break;
                        };
                        let Some(top) = items.last() else {
                            break;
                        };
                        if is_compound(top) || is_compound(slot_ref) {
                            break;
                        }
                        *slot_ref = items.pop().expect("checked non-empty");
                        ref_count -= 1;
                        ip += step;
                    }
                    op::LDLOC0..=op::LDLOC6 | op::LDLOC => {
                        let idx = if op == op::LDLOC {
                            insn.imm as usize
                        } else {
                            usize::from(op - op::LDLOC0)
                        };
                        if op != op::LDLOC && step == 1 && ref_count < max_stack {
                            let stloc_op = op::STLOC0 + (op - op::LDLOC0);
                            let remaining_insns = max_instructions - executed;
                            // 12-op counted accumulator loop superinstruction:
                            // `LDLOCc / PUSH_INT / cmp / branch / LDLOCa / LDLOCb / ADD / STLOCz /
                            //  LDLOCc' / INC / STLOCc' / (JMP|JMP_L back to this LDLOC)`.
                            // Runs one whole loop iteration in a single dispatch.
                            if remaining_insns >= 12
                                && ref_count + 2 <= max_stack
                                && ip + 1 < packed.len()
                                && let p1 = packed[ip + 1]
                                && let Some(imm_val) = packed_push_int_value(p1)
                                && let ip_cmp = ip + 1 + usize::from(p1.size)
                                && ip_cmp < packed.len()
                                && let cmp_insn = packed[ip_cmp]
                                && cmp_insn.size == 1
                                && matches!(
                                    cmp_insn.opcode,
                                    op::NUMEQUAL
                                        | op::NUMNOTEQUAL
                                        | op::LT
                                        | op::LE
                                        | op::GT
                                        | op::GE
                                )
                                && let ip_br = ip_cmp + 1
                                && ip_br < packed.len()
                                && let br_insn = packed[ip_br]
                                && matches!(
                                    br_insn.opcode,
                                    op::JMPIF | op::JMPIF_L | op::JMPIFNOT | op::JMPIFNOT_L
                                )
                                && br_insn.size != 0
                                && let Some(exit_target) = br_insn.jump_target()
                                && let ip_acc = ip_br + usize::from(br_insn.size)
                                && ip_acc + 4 <= packed.len()
                                && let a1 = packed[ip_acc]
                                && let a2 = packed[ip_acc + 1]
                                && let a3 = packed[ip_acc + 2]
                                && let a4 = packed[ip_acc + 3]
                                && (op::LDLOC0..=op::LDLOC6).contains(&a1.opcode)
                                && (op::LDLOC0..=op::LDLOC6).contains(&a2.opcode)
                                && a3.opcode == op::ADD
                                && (op::STLOC0..=op::STLOC6).contains(&a4.opcode)
                                && a1.size == 1
                                && a2.size == 1
                                && a3.size == 1
                                && a4.size == 1
                                && let ip_cnt = ip_acc + 4
                                && ip_cnt + 4 <= packed.len()
                                && let b1 = packed[ip_cnt]
                                && let b2 = packed[ip_cnt + 1]
                                && let b3 = packed[ip_cnt + 2]
                                && let b4 = packed[ip_cnt + 3]
                                && (op::LDLOC0..=op::LDLOC6).contains(&b1.opcode)
                                && b2.opcode == op::INC
                                && b3.opcode == op::STLOC0 + (b1.opcode - op::LDLOC0)
                                && matches!(b4.opcode, op::JMP | op::JMP_L)
                                && b1.size == 1
                                && b2.size == 1
                                && b3.size == 1
                                && b4.size != 0
                                && b4.jump_target() == Some(ip)
                                && let idx_a = usize::from(a1.opcode - op::LDLOC0)
                                && let idx_b = usize::from(a2.opcode - op::LDLOC0)
                                && let idx_z = usize::from(a4.opcode - op::STLOC0)
                                && let idx_count = usize::from(b1.opcode - op::LDLOC0)
                                && idx_z != idx_count
                                && let Some(cond_cost) = fused_cost4(
                                    plan,
                                    p1.opcode,
                                    cmp_insn.opcode,
                                    br_insn.opcode,
                                    cost,
                                    remaining_budget,
                                )
                                && let Some(slot) = locals.as_mut()
                                && let slice = slot.items_mut()
                                && idx < slice.len()
                                && idx_a < slice.len()
                                && idx_b < slice.len()
                                && idx_z < slice.len()
                                && idx_count < slice.len()
                                && !is_compound(&slice[idx_z])
                                && let Some(x0) = fast_i64(&slice[idx])
                                && let Some(a0) = fast_i64(&slice[idx_a])
                                && let Some(b0) = fast_i64(&slice[idx_b])
                                && let Some(c0) = fast_i64(&slice[idx_count])
                            {
                                let jump_when_true =
                                    br_insn.opcode == op::JMPIF || br_insn.opcode == op::JMPIF_L;
                                let mut xv = x0;
                                let mut av = a0;
                                let mut bv = b0;
                                let mut cv = c0;
                                let z_is_x = idx_z == idx;
                                let z_is_a = idx_z == idx_a;
                                let z_is_b = idx_z == idx_b;
                                let c_is_x = idx_count == idx;
                                let c_is_a = idx_count == idx_a;
                                let c_is_b = idx_count == idx_b;
                                let mut last_z: Option<i64> = None;
                                let mut last_count: Option<i64> = None;
                                let mut progressed = false;
                                let mut exit_branch = false;
                                let mut stop_fast = false;
                                let mut iter_cost: Option<u64> = None;
                                // The layout is fixed and all slot values stay small integers,
                                // so run whole iterations with the four read slots kept in
                                // registers and mirrored across aliases. Slot writes are
                                // flushed before leaving the batch, preserving canonical
                                // step semantics for every aliasing combination.
                                loop {
                                    if max_instructions.saturating_sub(executed) < 12 {
                                        break;
                                    }
                                    let remaining = match plan {
                                        Some(p) => p.budget_femto - spent_femto,
                                        None => u64::MAX,
                                    };
                                    if cost > remaining {
                                        stop_fast = true;
                                        break;
                                    }
                                    if cond_cost > remaining {
                                        break;
                                    }
                                    let cmp_result = match cmp_insn.opcode {
                                        op::NUMEQUAL => xv == imm_val,
                                        op::NUMNOTEQUAL => xv != imm_val,
                                        op::LT => xv < imm_val,
                                        op::LE => xv <= imm_val,
                                        op::GT => xv > imm_val,
                                        op::GE => xv >= imm_val,
                                        _ => unreachable!(),
                                    };
                                    if cmp_result == jump_when_true {
                                        executed += 4;
                                        spent_femto += cond_cost;
                                        ip = exit_target;
                                        exit_branch = true;
                                        break;
                                    }
                                    let total = match iter_cost {
                                        Some(total) => total,
                                        None => {
                                            let Some(total) = fused_cost_after(
                                                plan,
                                                [
                                                    a1.opcode,
                                                    a2.opcode,
                                                    op::ADD,
                                                    a4.opcode,
                                                    b1.opcode,
                                                    op::INC,
                                                    b3.opcode,
                                                    b4.opcode,
                                                ],
                                                cond_cost,
                                                remaining,
                                            ) else {
                                                break;
                                            };
                                            iter_cost = Some(total);
                                            total
                                        }
                                    };
                                    if total > remaining {
                                        break;
                                    }
                                    let Some(sum) = av.checked_add(bv) else {
                                        break;
                                    };
                                    let Some(counter_next) = cv.checked_add(1) else {
                                        break;
                                    };
                                    if z_is_x {
                                        xv = sum;
                                    }
                                    if z_is_a {
                                        av = sum;
                                    }
                                    if z_is_b {
                                        bv = sum;
                                    }
                                    if c_is_x {
                                        xv = counter_next;
                                    }
                                    if c_is_a {
                                        av = counter_next;
                                    }
                                    if c_is_b {
                                        bv = counter_next;
                                    }
                                    cv = counter_next;
                                    last_z = Some(sum);
                                    last_count = Some(counter_next);
                                    executed += 12;
                                    spent_femto += total;
                                    progressed = true;
                                }
                                if let Some(v) = last_z {
                                    slice[idx_z] = StackItem::Integer(VmInteger::small(v));
                                }
                                if let Some(v) = last_count {
                                    slice[idx_count] = StackItem::Integer(VmInteger::small(v));
                                }
                                if stop_fast {
                                    break 'fast;
                                }
                                if exit_branch || progressed {
                                    continue;
                                }
                            }
                            // Fast 2-op and 3-op general-purpose local-variable idioms:
                            //   1. `LDLOCx / binary_i64` (in-place ALU on stack top)
                            //   2. `LDLOCx / PUSH_INT / JMPcc` (zero-stack loop bound compare+branch)
                            //   3. `LDLOCx / PUSH_INT / binary_i64` (local + immediate ALU)
                            if remaining_insns >= 2 && ip + 1 < packed_len {
                                // SAFETY: `ip + 1 < packed_len`.
                                let i1 = unsafe { *packed.get_unchecked(ip + 1) };
                                if is_binary_alu_op(i1.opcode) && i1.size == 1 {
                                    let len = items.len();
                                    if len >= 1
                                        && let Some(slot) = locals.as_mut()
                                        && let Some(slot_ref) = slot.items_mut().get(idx)
                                        && let Some(b) = fast_i64(slot_ref)
                                    {
                                        // SAFETY: `len >= 1`, so `len - 1 < len`.
                                        let top = unsafe { items.get_unchecked_mut(len - 1) };
                                        if let Some(a) = fast_i64(top)
                                            && let Some(res) =
                                                eval_binary_i64(i1.opcode, a, b, max_shift)
                                            && let Some(c1) = single_opcode_cost(
                                                plan,
                                                i1.opcode,
                                                remaining_budget.saturating_sub(cost),
                                            )
                                        {
                                            // SAFETY: `fast_i64(top)` proved `*top` is trivial drop.
                                            unsafe {
                                                write_trivial(
                                                    top,
                                                    StackItem::Integer(VmInteger::small(res)),
                                                );
                                            }
                                            executed += 2;
                                            spent_femto += cost + c1;
                                            ip += 2;
                                            continue;
                                        }
                                    }
                                } else if remaining_insns >= 3
                                    && ref_count + 2 <= max_stack
                                    && let Some(imm_val) = packed_push_int_value(i1)
                                {
                                    let ip2 = ip + 1 + usize::from(i1.size);
                                    if ip2 < packed_len {
                                        // SAFETY: `ip2 < packed_len`.
                                        let i2 = unsafe { *packed.get_unchecked(ip2) };
                                        let op2 = i2.opcode;
                                        if (op::JMPEQ..=op::JMPLE_L).contains(&op2)
                                            && i2.size != 0
                                            && let Some(target) = i2.jump_target()
                                            && let Some(slot) = locals.as_mut()
                                            && let Some(slot_ref) = slot.items_mut().get(idx)
                                            && let Some(x1) = fast_i64(slot_ref)
                                            && let Some(total) = fused_cost3(
                                                plan,
                                                i1.opcode,
                                                op2,
                                                cost,
                                                remaining_budget,
                                            )
                                        {
                                            let take = match op2 {
                                                op::JMPEQ | op::JMPEQ_L => x1 == imm_val,
                                                op::JMPNE | op::JMPNE_L => x1 != imm_val,
                                                op::JMPGT | op::JMPGT_L => x1 > imm_val,
                                                op::JMPGE | op::JMPGE_L => x1 >= imm_val,
                                                op::JMPLT | op::JMPLT_L => x1 < imm_val,
                                                op::JMPLE | op::JMPLE_L => x1 <= imm_val,
                                                _ => unreachable!(),
                                            };
                                            executed += 3;
                                            spent_femto += total;
                                            ip = if take {
                                                target
                                            } else {
                                                ip2 + usize::from(i2.size)
                                            };
                                            continue;
                                        }
                                        if is_binary_alu_op(op2)
                                            && i2.size == 1
                                            && let Some(slot) = locals.as_mut()
                                            && let Some(x1) =
                                                slot.items_mut().get(idx).and_then(fast_i64)
                                            && let Some(res) =
                                                eval_binary_i64(op2, x1, imm_val, max_shift)
                                        {
                                            let ip3 = ip2 + 1;
                                            if remaining_insns >= 4 && ip3 < packed_len {
                                                // SAFETY: `ip3 < packed_len` was just verified.
                                                let i3 = unsafe { *packed.get_unchecked(ip3) };
                                                let op3 = i3.opcode;
                                                // 4-op `LDLOCx / PUSH_INT / bin1 / bin2`
                                                // (e.g. `top ^ (loc0 >> 1)`): folds directly
                                                // into top-of-stack with zero push/pop.
                                                if is_binary_alu_op(op3) && i3.size == 1 {
                                                    let len = items.len();
                                                    if len >= 1 {
                                                        // SAFETY: `len >= 1`, so `len - 1 < len`.
                                                        let top = unsafe {
                                                            items.get_unchecked_mut(len - 1)
                                                        };
                                                        if let Some(top_val) = fast_i64(top)
                                                            && let Some(res2) = eval_binary_i64(
                                                                op3, top_val, res, max_shift,
                                                            )
                                                            && let Some(total4) = fused_cost4(
                                                                plan,
                                                                i1.opcode,
                                                                op2,
                                                                op3,
                                                                cost,
                                                                remaining_budget,
                                                            )
                                                        {
                                                            // SAFETY: `fast_i64(top)` proved `*top`
                                                            // is trivial drop.
                                                            unsafe {
                                                                write_trivial(
                                                                    top,
                                                                    StackItem::Integer(
                                                                        VmInteger::small(res2),
                                                                    ),
                                                                );
                                                            }
                                                            executed += 4;
                                                            spent_femto += total4;
                                                            ip = ip3 + 1;
                                                            continue;
                                                        }
                                                    }
                                                } else if (op::STLOC0..=op::STLOC6).contains(&op3)
                                                    && i3.size == 1
                                                {
                                                    // 4-op `LDLOCx / PUSH_INT / bin1 / STLOCy`:
                                                    // writes directly into local slot (zero stack touch).
                                                    let dst_idx = usize::from(op3 - op::STLOC0);
                                                    let slice = slot.items_mut();
                                                    if dst_idx < slice.len() {
                                                        // SAFETY: `dst_idx < slice.len()`.
                                                        let dst_ref = unsafe {
                                                            slice.get_unchecked_mut(dst_idx)
                                                        };
                                                        if is_trivial_drop(dst_ref)
                                                            && let Some(total4) = fused_cost4(
                                                                plan,
                                                                i1.opcode,
                                                                op2,
                                                                op3,
                                                                cost,
                                                                remaining_budget,
                                                            )
                                                        {
                                                            // SAFETY: `is_trivial_drop(dst_ref)`
                                                            // proved `*dst_ref` holds no heap allocation.
                                                            unsafe {
                                                                write_trivial(
                                                                    dst_ref,
                                                                    StackItem::Integer(
                                                                        VmInteger::small(res),
                                                                    ),
                                                                );
                                                            }
                                                            executed += 4;
                                                            spent_femto += total4;
                                                            ip = ip3 + 1;
                                                            continue;
                                                        }
                                                    }
                                                }
                                            }
                                            if let Some(total) = fused_cost3(
                                                plan,
                                                i1.opcode,
                                                op2,
                                                cost,
                                                remaining_budget,
                                            ) {
                                                executed += 3;
                                                spent_femto += total;
                                                let adv = ip3 - ip;
                                                push_scalar(
                                                    items,
                                                    StackItem::Integer(VmInteger::small(res)),
                                                    &mut ref_count,
                                                    &mut ip,
                                                    adv,
                                                );
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                            // All other fast-loop idioms starting at LDLOCx consume at
                            // least 3 instructions and need two lookahead entries.
                            if remaining_insns >= 3 && ip + 2 < packed_len {
                                // SAFETY: `ip + 2 < packed_len`, so `ip + 1` and `ip + 2` are in-bounds.
                                let (i1, i2) = unsafe {
                                    (*packed.get_unchecked(ip + 1), *packed.get_unchecked(ip + 2))
                                };
                                if i1.opcode == op::INC && i1.size == 1 {
                                    if i2.opcode == stloc_op && i2.size == 1 {
                                        // 4-op loop counter + back-jump idiom:
                                        // `LDLOCx / INC / STLOCx / JMP_L`.
                                        // Peak ref_count is `ref_count + 1` (guarded above).
                                        if remaining_insns >= 4 && ip + 3 < packed_len {
                                            // SAFETY: `ip + 3 < packed_len`.
                                            let i3 = unsafe { *packed.get_unchecked(ip + 3) };
                                            if matches!(i3.opcode, op::JMP | op::JMP_L)
                                                && i3.size != 0
                                                && let Some(target) = i3.jump_target()
                                                && let Some(total) = fused_cost4(
                                                    plan,
                                                    op::INC,
                                                    stloc_op,
                                                    i3.opcode,
                                                    cost,
                                                    remaining_budget,
                                                )
                                                && let Some(slot) = locals.as_mut()
                                                && let Some(slot_ref) =
                                                    slot.items_mut().get_mut(idx)
                                                && let Some(v) = fast_i64(slot_ref)
                                                && let Some(next) = v.checked_add(1)
                                            {
                                                // SAFETY: `fast_i64(slot_ref)` proved trivial drop.
                                                unsafe {
                                                    write_trivial(
                                                        slot_ref,
                                                        StackItem::Integer(VmInteger::small(next)),
                                                    );
                                                }
                                                let back_edge = ip + 3;
                                                executed += 4;
                                                spent_femto += total;
                                                ip = target;
                                                #[cfg(target_arch = "x86_64")]
                                                if target < back_edge
                                                    && !rejected_back_edges[..rejected_len]
                                                        .contains(&(target, back_edge))
                                                {
                                                    match super::jit_loop::try_execute_jit_loop(
                                                        script,
                                                        packed,
                                                        script_bytes,
                                                        target,
                                                        back_edge,
                                                        locals,
                                                        plan,
                                                        max_instructions,
                                                        &mut executed,
                                                        &mut spent_femto,
                                                        ref_count,
                                                        max_stack,
                                                        max_shift,
                                                    ) {
                                                        super::jit_loop::JitAttempt::Executed(
                                                            next_ip,
                                                        ) => {
                                                            ip = next_ip;
                                                        }
                                                        super::jit_loop::JitAttempt::Unjittable => {
                                                            if rejected_len
                                                                < rejected_back_edges.len()
                                                            {
                                                                rejected_back_edges[rejected_len] =
                                                                    (target, back_edge);
                                                                rejected_len += 1;
                                                            }
                                                        }
                                                        super::jit_loop::JitAttempt::SkipOnce => {}
                                                    }
                                                }
                                                continue;
                                            }
                                        }
                                        // 3-op loop counter idiom: `LDLOCx / INC / STLOCx`.
                                        // Peak ref_count is `ref_count + 1` (guarded above).
                                        if let Some(total) = fused_cost3(
                                            plan,
                                            op::INC,
                                            stloc_op,
                                            cost,
                                            remaining_budget,
                                        ) && let Some(slot) = locals.as_mut()
                                            && let Some(slot_ref) = slot.items_mut().get_mut(idx)
                                            && let Some(v) = fast_i64(slot_ref)
                                            && let Some(next) = v.checked_add(1)
                                        {
                                            // SAFETY: `fast_i64(slot_ref)` proved trivial drop.
                                            unsafe {
                                                write_trivial(
                                                    slot_ref,
                                                    StackItem::Integer(VmInteger::small(next)),
                                                );
                                            }
                                            executed += 3;
                                            spent_femto += total;
                                            ip += 3;
                                            continue;
                                        }
                                    } else if i2.opcode == op::DUP
                                        && i2.size == 1
                                        && ref_count + 2 <= max_stack
                                        && remaining_insns >= 4
                                        && ip + 3 < packed.len()
                                    {
                                        // 4-op `LDLOCx / INC / DUP / STLOCx` idiom, and the
                                        // 6-op counted self-loop superinstruction:
                                        // `LDLOCx / INC / DUP / STLOCx / PUSH_INT / JMPcc -> ip`.
                                        let i3 = packed[ip + 3];
                                        if i3.opcode == stloc_op
                                            && i3.size == 1
                                            && let Some(slot) = locals.as_mut()
                                            && let Some(slot_ref) = slot.items_mut().get_mut(idx)
                                            && !is_compound(slot_ref)
                                            && let Some(v) = fast_i64(slot_ref)
                                        {
                                            if remaining_insns >= 6
                                                && ip + 4 < packed.len()
                                                && let p4 = packed[ip + 4]
                                                && let Some(imm_val) = packed_push_int_value(p4)
                                                && let ip_jmp = ip + 4 + usize::from(p4.size)
                                                && ip_jmp < packed.len()
                                                && let j5 = packed[ip_jmp]
                                                && (op::JMPEQ..=op::JMPLE_L).contains(&j5.opcode)
                                                && j5.size != 0
                                                && j5.jump_target() == Some(ip)
                                                && let Some(iter_cost) = fused_cost_after(
                                                    plan,
                                                    [
                                                        op::INC,
                                                        op::DUP,
                                                        stloc_op,
                                                        p4.opcode,
                                                        j5.opcode,
                                                    ],
                                                    cost,
                                                    remaining_budget,
                                                )
                                            {
                                                let max_by_insns =
                                                    (max_instructions - executed) / 6;
                                                let max_by_gas = match plan {
                                                    Some(p) if iter_cost > 0 => {
                                                        (p.budget_femto - spent_femto) / iter_cost
                                                    }
                                                    _ => u64::MAX,
                                                };
                                                let max_by_i64 =
                                                    (i128::from(i64::MAX) - i128::from(v)) as u64;
                                                let budget_iters =
                                                    max_by_insns.min(max_by_gas).min(max_by_i64);
                                                if budget_iters > 0 {
                                                    let needed_to_exit: Option<u64> = match j5
                                                        .opcode
                                                    {
                                                        op::JMPLT | op::JMPLT_L => {
                                                            if i128::from(v) + 1
                                                                >= i128::from(imm_val)
                                                            {
                                                                Some(1)
                                                            } else {
                                                                Some(
                                                                    (i128::from(imm_val)
                                                                        - i128::from(v))
                                                                        as u64,
                                                                )
                                                            }
                                                        }
                                                        op::JMPLE | op::JMPLE_L => {
                                                            if v >= imm_val {
                                                                Some(1)
                                                            } else {
                                                                Some(
                                                                    (i128::from(imm_val)
                                                                        - i128::from(v)
                                                                        + 1)
                                                                        as u64,
                                                                )
                                                            }
                                                        }
                                                        op::JMPNE | op::JMPNE_L => {
                                                            if imm_val > v {
                                                                Some(
                                                                    (i128::from(imm_val)
                                                                        - i128::from(v))
                                                                        as u64,
                                                                )
                                                            } else {
                                                                None
                                                            }
                                                        }
                                                        op::JMPEQ | op::JMPEQ_L => {
                                                            if i128::from(v) + 1
                                                                == i128::from(imm_val)
                                                            {
                                                                Some(2)
                                                            } else {
                                                                Some(1)
                                                            }
                                                        }
                                                        op::JMPGT | op::JMPGT_L => {
                                                            if i128::from(v) < i128::from(imm_val) {
                                                                Some(1)
                                                            } else {
                                                                None
                                                            }
                                                        }
                                                        op::JMPGE | op::JMPGE_L => {
                                                            if i128::from(v) + 1
                                                                < i128::from(imm_val)
                                                            {
                                                                Some(1)
                                                            } else {
                                                                None
                                                            }
                                                        }
                                                        _ => unreachable!(),
                                                    };
                                                    let (iters, exited) = match needed_to_exit {
                                                        Some(n) if n <= budget_iters => (n, true),
                                                        _ => (budget_iters, false),
                                                    };
                                                    let final_val =
                                                        (i128::from(v) + i128::from(iters)) as i64;
                                                    executed += iters * 6;
                                                    spent_femto += iters * iter_cost;
                                                    *slot_ref = StackItem::Integer(
                                                        VmInteger::small(final_val),
                                                    );
                                                    if exited {
                                                        ip = ip_jmp + usize::from(j5.size);
                                                    }
                                                    continue;
                                                }
                                            }
                                            if let Some(next) = v.checked_add(1)
                                                && let Some(total) = fused_cost4(
                                                    plan,
                                                    op::INC,
                                                    op::DUP,
                                                    stloc_op,
                                                    cost,
                                                    remaining_budget,
                                                )
                                            {
                                                let next_item =
                                                    StackItem::Integer(VmInteger::small(next));
                                                *slot_ref = next_item.clone();
                                                items.push(next_item);
                                                ref_count += 1;
                                                executed += 4;
                                                spent_femto += total;
                                                ip += 4;
                                                continue;
                                            }
                                        }
                                    }
                                } else if ref_count + 2 <= max_stack
                                    && remaining_insns >= 4
                                    && ip + 3 < packed.len()
                                {
                                    let i3 = packed[ip + 3];
                                    // 4-op accumulator idiom: `LDLOCx / LDLOCy / ADD / STLOCz`.
                                    // Peak ref_count is `ref_count + 2` (guarded above).
                                    if (op::LDLOC0..=op::LDLOC6).contains(&i1.opcode)
                                        && i2.opcode == op::ADD
                                        && (op::STLOC0..=op::STLOC6).contains(&i3.opcode)
                                        && i1.size == 1
                                        && i2.size == 1
                                        && i3.size == 1
                                        && let Some(total) = fused_cost4(
                                            plan,
                                            i1.opcode,
                                            op::ADD,
                                            i3.opcode,
                                            cost,
                                            remaining_budget,
                                        )
                                        && let Some(slot) = locals.as_mut()
                                    {
                                        let idx_y = usize::from(i1.opcode - op::LDLOC0);
                                        let idx_z = usize::from(i3.opcode - op::STLOC0);
                                        let slice = slot.items_mut();
                                        if idx < slice.len()
                                            && idx_y < slice.len()
                                            && idx_z < slice.len()
                                            && !is_compound(&slice[idx_z])
                                            && let (Some(a), Some(b)) =
                                                (fast_i64(&slice[idx]), fast_i64(&slice[idx_y]))
                                            && let Some(sum) = a.checked_add(b)
                                        {
                                            slice[idx_z] =
                                                StackItem::Integer(VmInteger::small(sum));
                                            executed += 4;
                                            spent_femto += total;
                                            ip += 4;
                                            continue;
                                        }
                                    }
                                    // 4-op counted-loop idiom: `LDLOCx / PUSH_INT / cmp / branch`.
                                    // Peak ref_count is `ref_count + 2` (guarded above).
                                    // The packed table is indexed by byte offset, so look
                                    // ahead past multi-byte immediates using `i1.size`.
                                    let ip2 = ip + 1 + usize::from(i1.size);
                                    if ip2 < packed.len() {
                                        let c2 = packed[ip2];
                                        let ip3 = ip2 + usize::from(c2.size);
                                        if let Some(imm_val) = packed_push_int_value(i1)
                                            && matches!(
                                                c2.opcode,
                                                op::NUMEQUAL
                                                    | op::NUMNOTEQUAL
                                                    | op::LT
                                                    | op::LE
                                                    | op::GT
                                                    | op::GE
                                            )
                                            && c2.size == 1
                                            && ip3 < packed.len()
                                            && let c3 = packed[ip3]
                                            && matches!(
                                                c3.opcode,
                                                op::JMPIF
                                                    | op::JMPIF_L
                                                    | op::JMPIFNOT
                                                    | op::JMPIFNOT_L
                                            )
                                            && c3.size != 0
                                            && let Some(target) = c3.jump_target()
                                            && let Some(total) = fused_cost4(
                                                plan,
                                                i1.opcode,
                                                c2.opcode,
                                                c3.opcode,
                                                cost,
                                                remaining_budget,
                                            )
                                            && let Some(slot) = locals.as_mut()
                                            && let Some(slot_ref) = slot.items_mut().get(idx)
                                            && !is_compound(slot_ref)
                                            && let Some(x) = fast_i64(slot_ref)
                                        {
                                            let cmp = match c2.opcode {
                                                op::NUMEQUAL => x == imm_val,
                                                op::NUMNOTEQUAL => x != imm_val,
                                                op::LT => x < imm_val,
                                                op::LE => x <= imm_val,
                                                op::GT => x > imm_val,
                                                op::GE => x >= imm_val,
                                                _ => unreachable!(),
                                            };
                                            let jump_when_true =
                                                c3.opcode == op::JMPIF || c3.opcode == op::JMPIF_L;
                                            executed += 4;
                                            spent_femto += total;
                                            ip = if cmp == jump_when_true {
                                                target
                                            } else {
                                                ip + step
                                                    + usize::from(i1.size)
                                                    + usize::from(c2.size)
                                                    + usize::from(c3.size)
                                            };
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                        if ref_count >= max_stack {
                            break;
                        }
                        let Some(slot) = locals.as_mut() else {
                            break;
                        };
                        let Some(val) = slot.items_mut().get(idx) else {
                            break;
                        };
                        if is_compound(val) {
                            break;
                        }
                        push_scalar(items, fast_clone_scalar(val), &mut ref_count, &mut ip, step);
                    }
                    op::STLOC0..=op::STLOC6 | op::STLOC => {
                        let idx = if op == op::STLOC {
                            insn.imm as usize
                        } else {
                            usize::from(op - op::STLOC0)
                        };
                        let Some(slot) = locals.as_mut() else {
                            break;
                        };
                        let Some(slot_ref) = slot.items_mut().get_mut(idx) else {
                            break;
                        };
                        let len = items.len();
                        if len == 0 {
                            break;
                        }
                        // SAFETY: `len >= 1`, so `len - 1 < len`.
                        let top = unsafe { items.get_unchecked(len - 1) };
                        if is_compound(top) || is_compound(slot_ref) {
                            break;
                        }
                        if is_trivial_drop(top) && is_trivial_drop(slot_ref) {
                            // SAFETY: `len >= 1` and both `top` and `slot_ref` hold no heap
                            // allocation (`is_trivial_drop`), so copying out, shrinking `items`,
                            // and overwriting `slot_ref` without running drop glue is sound.
                            unsafe {
                                let val = std::ptr::read(top);
                                pop_trivial_unchecked(items);
                                write_trivial(slot_ref, val);
                            }
                        } else {
                            *slot_ref = items.pop().expect("checked non-empty");
                        }
                        ref_count -= 1;
                        ip += step;
                    }
                    op::LDARG0..=op::LDARG6 | op::LDARG => {
                        if ref_count >= max_stack {
                            break;
                        }
                        let idx = if op == op::LDARG {
                            insn.imm as usize
                        } else {
                            usize::from(op - op::LDARG0)
                        };
                        let Some(slot) = arguments.as_mut() else {
                            break;
                        };
                        let Some(val) = slot.items_mut().get(idx) else {
                            break;
                        };
                        if is_compound(val) {
                            break;
                        }
                        push_scalar(items, fast_clone_scalar(val), &mut ref_count, &mut ip, step);
                    }
                    op::STARG0..=op::STARG6 | op::STARG => {
                        let idx = if op == op::STARG {
                            insn.imm as usize
                        } else {
                            usize::from(op - op::STARG0)
                        };
                        let Some(slot) = arguments.as_mut() else {
                            break;
                        };
                        let Some(slot_ref) = slot.items_mut().get_mut(idx) else {
                            break;
                        };
                        let Some(top) = items.last() else {
                            break;
                        };
                        if is_compound(top) || is_compound(slot_ref) {
                            break;
                        }
                        *slot_ref = items.pop().expect("checked non-empty");
                        ref_count -= 1;
                        ip += step;
                    }
                    op::DEPTH => {
                        if ref_count >= max_stack {
                            break;
                        }
                        let Ok(depth_i64) = i64::try_from(items.len()) else {
                            break;
                        };
                        push_scalar(
                            items,
                            StackItem::Integer(VmInteger::small(depth_i64)),
                            &mut ref_count,
                            &mut ip,
                            step,
                        );
                    }
                    op::DROP => {
                        let Some(top) = items.last() else {
                            break;
                        };
                        if is_compound(top) {
                            break;
                        }
                        items.pop();
                        ref_count -= 1;
                        ip += step;
                    }
                    op::NIP => {
                        let len = items.len();
                        if len < 2 || is_compound(&items[len - 2]) {
                            break;
                        }
                        items.remove(len - 2);
                        ref_count -= 1;
                        ip += step;
                    }
                    op::DUP => {
                        if ref_count >= max_stack {
                            break;
                        }
                        let Some(top) = items.last() else {
                            break;
                        };
                        if is_compound(top) {
                            break;
                        }
                        let dup_item = top.clone();
                        push_scalar(items, dup_item, &mut ref_count, &mut ip, step);
                    }
                    op::PICK => {
                        let len = items.len();
                        if len < 2 {
                            break;
                        }
                        let Some(raw_idx) = fast_i64(&items[len - 1]) else {
                            break;
                        };
                        if raw_idx < 0 {
                            break;
                        }
                        let Ok(n) = usize::try_from(raw_idx) else {
                            break;
                        };
                        let remaining = len - 1;
                        if n >= remaining {
                            break;
                        }
                        let target = &items[remaining - 1 - n];
                        if is_compound(target) {
                            break;
                        }
                        // Pop index (-1 ref) and push cloned scalar (+1 ref): net delta 0.
                        let cloned = target.clone();
                        items[len - 1] = cloned;
                        ip += step;
                    }
                    op::OVER => {
                        let len = items.len();
                        if len < 2 || ref_count >= max_stack || is_compound(&items[len - 2]) {
                            break;
                        }
                        let over_item = items[len - 2].clone();
                        push_scalar(items, over_item, &mut ref_count, &mut ip, step);
                    }
                    op::TUCK => {
                        let len = items.len();
                        if len < 2 || ref_count >= max_stack || is_compound(&items[len - 1]) {
                            break;
                        }
                        let tuck_item = items[len - 1].clone();
                        items.insert(len - 2, tuck_item);
                        ref_count += 1;
                        ip += step;
                    }
                    op::SWAP => {
                        let len = items.len();
                        if len < 2 {
                            break;
                        }
                        items.swap(len - 1, len - 2);
                        ip += step;
                    }
                    op::ROT => {
                        let len = items.len();
                        if len < 3 {
                            break;
                        }
                        items[len - 3..len].rotate_left(1);
                        ip += step;
                    }
                    op::REVERSE3 => {
                        let len = items.len();
                        if len < 3 {
                            break;
                        }
                        items[len - 3..len].reverse();
                        ip += step;
                    }
                    op::REVERSE4 => {
                        let len = items.len();
                        if len < 4 {
                            break;
                        }
                        items[len - 4..len].reverse();
                        ip += step;
                    }
                    op::ISNULL => {
                        let Some(top) = items.last_mut() else {
                            break;
                        };
                        if is_compound(top) {
                            break;
                        }
                        *top = StackItem::Boolean(matches!(top, StackItem::Null));
                        ip += step;
                    }
                    op::ISTYPE => {
                        if step != 2 || ip + 1 >= script_bytes.len() {
                            break;
                        }
                        let type_byte = script_bytes[ip + 1];
                        let Some(target_type) = crate::StackItemType::from_byte(type_byte) else {
                            break;
                        };
                        if target_type == crate::StackItemType::Any {
                            break;
                        }
                        let Some(top) = items.last_mut() else {
                            break;
                        };
                        if is_compound(top) {
                            break;
                        }
                        *top = StackItem::Boolean(top.stack_item_type() == target_type);
                        ip += step;
                    }
                    op::SIZE => {
                        let Some(top) = items.last_mut() else {
                            break;
                        };
                        match top {
                            StackItem::Array(arr) => {
                                let Some((sz, extra, dyn_cost)) =
                                    arr.try_release_for_size_mut(|extra| {
                                        let coeff = 100u64 * (extra as u64) + 2693u64;
                                        dynamic_opcode_cost(
                                            plan,
                                            static_cost,
                                            coeff,
                                            remaining_budget,
                                        )
                                    })
                                else {
                                    break;
                                };
                                let Ok(sz_i64) = i64::try_from(sz) else {
                                    // Unreachable on 64-bit platforms (`usize <= i64::MAX` for Vec len),
                                    // restore stack_references defensively if ever hit.
                                    arr.increment_stack_references(1);
                                    break;
                                };
                                *top = StackItem::Integer(VmInteger::small(sz_i64));
                                ref_count -= extra as isize;
                                cost = dyn_cost;
                                ip += step;
                            }
                            StackItem::Struct(st) => {
                                let Some((sz, extra, dyn_cost)) =
                                    st.try_release_for_size_mut(|extra| {
                                        let coeff = 100u64 * (extra as u64) + 2693u64;
                                        dynamic_opcode_cost(
                                            plan,
                                            static_cost,
                                            coeff,
                                            remaining_budget,
                                        )
                                    })
                                else {
                                    break;
                                };
                                let Ok(sz_i64) = i64::try_from(sz) else {
                                    st.increment_stack_references(1);
                                    break;
                                };
                                *top = StackItem::Integer(VmInteger::small(sz_i64));
                                ref_count -= extra as isize;
                                cost = dyn_cost;
                                ip += step;
                            }
                            StackItem::ByteString(data) => {
                                let Ok(sz_i64) = i64::try_from(data.len()) else {
                                    break;
                                };
                                let Some(dyn_cost) =
                                    dynamic_opcode_cost(plan, static_cost, 2693, remaining_budget)
                                else {
                                    break;
                                };
                                *top = StackItem::Integer(VmInteger::small(sz_i64));
                                cost = dyn_cost;
                                ip += step;
                            }
                            StackItem::Buffer(data) => {
                                let Ok(sz_i64) = i64::try_from(data.len()) else {
                                    break;
                                };
                                let Some(dyn_cost) =
                                    dynamic_opcode_cost(plan, static_cost, 2693, remaining_budget)
                                else {
                                    break;
                                };
                                *top = StackItem::Integer(VmInteger::small(sz_i64));
                                cost = dyn_cost;
                                ip += step;
                            }
                            StackItem::Boolean(_) => {
                                let Some(dyn_cost) =
                                    dynamic_opcode_cost(plan, static_cost, 2693, remaining_budget)
                                else {
                                    break;
                                };
                                *top = StackItem::Integer(VmInteger::small(1));
                                cost = dyn_cost;
                                ip += step;
                            }
                            StackItem::Integer(integer) => {
                                let Ok(sz_i64) = i64::try_from(integer.neo_vm_byte_len()) else {
                                    break;
                                };
                                let Some(dyn_cost) =
                                    dynamic_opcode_cost(plan, static_cost, 2693, remaining_budget)
                                else {
                                    break;
                                };
                                *top = StackItem::Integer(VmInteger::small(sz_i64));
                                cost = dyn_cost;
                                ip += step;
                            }
                            _ => break,
                        }
                    }
                    op::CAT => {
                        let len = items.len();
                        if len < 2 {
                            break;
                        }
                        let (l1, l2) = match (&items[len - 2], &items[len - 1]) {
                            (StackItem::ByteString(a), StackItem::ByteString(b)) => {
                                (a.len(), b.len())
                            }
                            (StackItem::ByteString(a), StackItem::Buffer(b)) => (a.len(), b.len()),
                            (StackItem::Buffer(a), StackItem::ByteString(b)) => (a.len(), b.len()),
                            (StackItem::Buffer(a), StackItem::Buffer(b)) => (a.len(), b.len()),
                            _ => break,
                        };
                        let Some(total_len) = l1.checked_add(l2) else {
                            break;
                        };
                        if total_len > max_item_size {
                            break;
                        }
                        let coeff = 8u64 * (total_len as u64) + 2706u64;
                        let Some(dyn_cost) =
                            dynamic_opcode_cost(plan, static_cost, coeff, remaining_budget)
                        else {
                            break;
                        };
                        let mut out = Vec::with_capacity(total_len);
                        match &items[len - 2] {
                            StackItem::ByteString(a) => out.extend_from_slice(a.as_slice()),
                            StackItem::Buffer(a) => a.with_data(|b| out.extend_from_slice(b)),
                            _ => unreachable!(),
                        }
                        match &items[len - 1] {
                            StackItem::ByteString(b) => out.extend_from_slice(b.as_slice()),
                            StackItem::Buffer(b) => b.with_data(|s| out.extend_from_slice(s)),
                            _ => unreachable!(),
                        }
                        items.pop();
                        items[len - 2] = StackItem::from_buffer(out);
                        ref_count -= 1;
                        cost = dyn_cost;
                        ip += step;
                    }
                    op::INITSLOT => {
                        if step != 3
                            || locals.is_some()
                            || arguments.is_some()
                            || ip + 2 >= script_bytes.len()
                        {
                            break;
                        }
                        let local_count = script_bytes[ip + 1] as usize;
                        let argument_count = script_bytes[ip + 2] as usize;
                        if (local_count == 0 && argument_count == 0) || items.len() < argument_count
                        {
                            break;
                        }
                        let new_rc = ref_count + local_count as isize;
                        if new_rc > max_stack {
                            break;
                        }
                        let coeff = 67u64 * (local_count as u64)
                            + 160u64 * (argument_count as u64)
                            + 1702u64;
                        let Some(dyn_cost) =
                            dynamic_opcode_cost(plan, static_cost, coeff, remaining_budget)
                        else {
                            break;
                        };
                        if local_count > 0 {
                            *locals = Some(crate::slot::Slot::new(local_count, engine_rc.clone()));
                            // `Slot::new` already updated `self.reference_counter` directly.
                            external_rc_delta += local_count as isize;
                            ref_count = new_rc;
                        }
                        if argument_count > 0 {
                            let mut arg_items = Vec::with_capacity(argument_count);
                            for _ in 0..argument_count {
                                arg_items.push(items.pop().expect("argument_count checked"));
                            }
                            *arguments = Some(crate::slot::Slot::from_popped_items(
                                arg_items,
                                engine_rc.clone(),
                            ));
                        }
                        cost = dyn_cost;
                        ip += step;
                    }
                    op::EQUAL | op::NOTEQUAL => {
                        let len = items.len();
                        if !can_equal || len < 2 {
                            break;
                        }
                        let Some(eq) = fast_scalar_equals(
                            &items[len - 2],
                            &items[len - 1],
                            max_comparable_size,
                        ) else {
                            break;
                        };
                        let res = if op == op::EQUAL { eq } else { !eq };
                        items.pop();
                        items[len - 2] = StackItem::Boolean(res);
                        ref_count -= 1;
                        ip += step;
                    }
                    op::INC | op::DEC | op::NEGATE | op::ABS | op::SIGN | op::INVERT => {
                        let len = items.len();
                        let Some(top) = items.last() else {
                            break;
                        };
                        let res = if let Some(v) = fast_i64(top) {
                            match op {
                                op::INC => v.checked_add(1).map(VmInteger::small),
                                op::DEC => v.checked_sub(1).map(VmInteger::small),
                                op::NEGATE => v.checked_neg().map(VmInteger::small),
                                op::ABS => v.checked_abs().map(VmInteger::small),
                                op::SIGN => Some(VmInteger::small(v.signum())),
                                op::INVERT => Some(VmInteger::small(!v)),
                                _ => unreachable!(),
                            }
                            .or_else(|| {
                                eval_unary_i128(op, i128::from(v)).map(VmInteger::from_i128)
                            })
                        } else if let Some(v) = fast_i128(top) {
                            eval_unary_i128(op, v).map(VmInteger::from_i128)
                        } else {
                            None
                        };
                        let Some(res) = res else {
                            break;
                        };
                        items[len - 1] = StackItem::Integer(res);
                        ip += step;
                    }
                    op::NOT | op::NZ => {
                        let len = items.len();
                        let Some(top) = items.last() else {
                            break;
                        };
                        let res = if op == op::NOT {
                            let Some(b) = fast_bool(top) else {
                                break;
                            };
                            !b
                        } else {
                            match top {
                                StackItem::Integer(i) => !i.is_zero(),
                                _ => break,
                            }
                        };
                        items[len - 1] = StackItem::Boolean(res);
                        ip += step;
                    }
                    op::ADD
                    | op::SUB
                    | op::MUL
                    | op::DIV
                    | op::MOD
                    | op::AND
                    | op::OR
                    | op::XOR
                    | op::SHL
                    | op::SHR
                    | op::MIN
                    | op::MAX => {
                        let len = items.len();
                        if len < 2 {
                            break;
                        }
                        // SAFETY: `len >= 2`, so `len - 2` and `len - 1` are in bounds.
                        let (a_item, b_item) =
                            unsafe { (items.get_unchecked(len - 2), items.get_unchecked(len - 1)) };
                        let res = match (fast_i64(a_item), fast_i64(b_item)) {
                            (Some(a), Some(b)) => eval_binary_i64(op, a, b, max_shift)
                                .map(VmInteger::small)
                                .or_else(|| {
                                    eval_binary_i128(
                                        op,
                                        i128::from(a),
                                        i128::from(b),
                                        i128::from(max_shift),
                                    )
                                    .map(VmInteger::from_i128)
                                }),
                            _ => match (fast_i128(a_item), fast_i128(b_item)) {
                                (Some(a), Some(b)) => {
                                    eval_binary_i128(op, a, b, i128::from(max_shift))
                                        .map(VmInteger::from_i128)
                                }
                                _ => None,
                            },
                        };
                        let Some(res) = res else {
                            break;
                        };
                        // SAFETY: Both top items matched `fast_i64` or `fast_i128` (`is_inline()`),
                        // so neither holds heap allocations and `len >= 2`.
                        unsafe {
                            pop_trivial_unchecked(items);
                            write_trivial(
                                items.get_unchecked_mut(len - 2),
                                StackItem::Integer(res),
                            );
                        }
                        ref_count -= 1;
                        ip += step;
                    }
                    op::BOOLAND | op::BOOLOR => {
                        let len = items.len();
                        if len < 2 {
                            break;
                        }
                        let (Some(a), Some(b)) =
                            (fast_bool(&items[len - 2]), fast_bool(&items[len - 1]))
                        else {
                            break;
                        };
                        let res = if op == op::BOOLAND { a && b } else { a || b };
                        items.pop();
                        items[len - 2] = StackItem::Boolean(res);
                        ref_count -= 1;
                        ip += step;
                    }
                    op::NUMEQUAL | op::NUMNOTEQUAL | op::LT | op::LE | op::GT | op::GE => {
                        let len = items.len();
                        if len < 2 {
                            break;
                        }
                        let res = match (fast_i64(&items[len - 2]), fast_i64(&items[len - 1])) {
                            (Some(a), Some(b)) => match op {
                                op::NUMEQUAL => a == b,
                                op::NUMNOTEQUAL => a != b,
                                op::LT => a < b,
                                op::LE => a <= b,
                                op::GT => a > b,
                                op::GE => a >= b,
                                _ => unreachable!(),
                            },
                            _ => match (fast_i128(&items[len - 2]), fast_i128(&items[len - 1])) {
                                (Some(a), Some(b)) => match op {
                                    op::NUMEQUAL => a == b,
                                    op::NUMNOTEQUAL => a != b,
                                    op::LT => a < b,
                                    op::LE => a <= b,
                                    op::GT => a > b,
                                    op::GE => a >= b,
                                    _ => unreachable!(),
                                },
                                _ => break,
                            },
                        };
                        items.pop();
                        items[len - 2] = StackItem::Boolean(res);
                        ref_count -= 1;
                        ip += step;
                    }
                    op::WITHIN => {
                        let len = items.len();
                        if len < 3 {
                            break;
                        }
                        let res = match (
                            fast_i64(&items[len - 3]),
                            fast_i64(&items[len - 2]),
                            fast_i64(&items[len - 1]),
                        ) {
                            (Some(x), Some(lower), Some(upper)) => lower <= x && x < upper,
                            _ => match (
                                fast_i128(&items[len - 3]),
                                fast_i128(&items[len - 2]),
                                fast_i128(&items[len - 1]),
                            ) {
                                (Some(x), Some(lower), Some(upper)) => lower <= x && x < upper,
                                _ => break,
                            },
                        };
                        items.truncate(len - 2);
                        items[len - 3] = StackItem::Boolean(res);
                        ref_count -= 2;
                        ip += step;
                    }
                    op::PACK => {
                        let Some(count_i64) = items.last().and_then(fast_i64) else {
                            break;
                        };
                        if count_i64 < 0 || count_i64 > max_stack as i64 {
                            break;
                        }
                        let count = count_i64 as usize;
                        if items.len() <= count || ref_count > max_stack {
                            break;
                        }
                        let coeff = 173u64 * (count as u64) + 2649u64;
                        let Some(dyn_cost) =
                            dynamic_opcode_cost(plan, static_cost, coeff, remaining_budget)
                        else {
                            break;
                        };
                        // Fuse `PACK(1..=4) -> PUSH(flags) -> PUSHDATA1(method) ->
                        // PUSHDATA1(hash20) -> SYSCALL(Contract.Call)` directly into
                        // the host's stateless native call fast path, bypassing both
                        // the temporary `Array` allocation and the three scalar pushes.
                        if !has_vm_callbacks
                            && step == 1
                            && (1..=4).contains(&count)
                            && max_instructions - executed >= 8
                            && ref_count + 3 <= max_stack
                            && let (Some(h), Some(p)) = (host.as_deref_mut(), plan.as_ref())
                        {
                            let ip1 = ip + 1;
                            if ip1 < packed_len {
                                // SAFETY: `ip1 < packed_len == packed.len()`.
                                let i1 = unsafe { *packed.get_unchecked(ip1) };
                                if let Some(flags_val) = packed_push_int_value(i1) {
                                    let ip2 = ip1 + usize::from(i1.size);
                                    if ip2 < packed_len {
                                        // SAFETY: `ip2 < packed_len == packed.len()`.
                                        let i2 = unsafe { *packed.get_unchecked(ip2) };
                                        let s2 = usize::from(i2.size);
                                        if i2.opcode == op::PUSHDATA1
                                            && s2 >= 2
                                            && ip2 + s2 <= script_bytes.len()
                                        {
                                            let method_len = usize::from(script_bytes[ip2 + 1]);
                                            let ip3 = ip2 + s2;
                                            if s2 == 2 + method_len
                                                && method_len <= max_item_size
                                                && 20 <= max_item_size
                                                && ip3 < packed_len
                                            {
                                                // SAFETY: `ip3 < packed_len == packed.len()`.
                                                let i3 = unsafe { *packed.get_unchecked(ip3) };
                                                let ip4 = ip3 + 22;
                                                if i3.opcode == op::PUSHDATA1
                                                    && i3.size == 22
                                                    && ip4 < packed_len
                                                    && ip3 + 22 <= script_bytes.len()
                                                    && script_bytes[ip3 + 1] == 20
                                                {
                                                    // SAFETY: `ip4 < packed_len == packed.len()`.
                                                    let i4 = unsafe { *packed.get_unchecked(ip4) };
                                                    if i4.opcode == op::SYSCALL
                                                        && i4.size == 5
                                                        && let Some(prefix_femto) = fused_cost_after(
                                                            plan,
                                                            [
                                                                i1.opcode,
                                                                op::PUSHDATA1,
                                                                op::PUSHDATA1,
                                                                op::SYSCALL,
                                                            ],
                                                            dyn_cost,
                                                            remaining_budget,
                                                        )
                                                    {
                                                        let method = &script_bytes
                                                            [ip2 + 2..ip2 + 2 + method_len];
                                                        let contract_hash: &[u8; 20] =
                                                            (&script_bytes[ip3 + 2..ip3 + 22])
                                                                .try_into()
                                                                .expect("20-byte PUSHDATA1 slice");
                                                        if let Some(outcome) = h
                                                            .try_invoke_in_burst_packed_contract_call(
                                                                i4.imm as u32,
                                                                count,
                                                                flags_val,
                                                                method,
                                                                contract_hash,
                                                                items,
                                                                &limits,
                                                                invocation_depth,
                                                                &mut ref_count,
                                                                executed,
                                                                max_instructions,
                                                                prefix_femto,
                                                                &mut spent_femto,
                                                                p.budget_femto,
                                                            )
                                                        {
                                                            executed += outcome.instructions;
                                                            ip = ip4 + 5;
                                                            continue;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        items.pop();
                        let split = items.len() - count;
                        let arr = crate::stack_item::Array::new_from_builder_with_stack_ref(
                            count,
                            1,
                            |packed| {
                                for item in items.drain(split..).rev() {
                                    packed.push(item);
                                }
                            },
                        );
                        items.push(StackItem::Array(arr));
                        cost = dyn_cost;
                        ip += step;
                    }
                    op::SYSCALL => {
                        if has_vm_callbacks || step != 5 {
                            break;
                        }
                        let (Some(h), Some(p)) = (host.as_deref_mut(), plan.as_mut()) else {
                            break;
                        };
                        let Some(outcome) = h.try_invoke_in_burst_syscall(
                            insn.imm as u32,
                            items,
                            &limits,
                            invocation_depth,
                            &mut ref_count,
                            executed,
                            max_instructions,
                            &mut spent_femto,
                            &mut p.budget_femto,
                        ) else {
                            break;
                        };
                        executed += outcome.instructions;
                        ip += step;
                        continue;
                    }
                    _ => break,
                }

                executed += 1;
                spent_femto += cost;
            }

            ip
        };

        if let Some(context) = self.invocation_stack.last_mut() {
            context.set_instruction_pointer(new_ip);
        }
        self.instructions_executed = executed;
        self.reference_counter
            .add_signed(ref_count - initial_ref_count - external_rc_delta);
        if spent_femto != 0
            && let Some(h) = host
        {
            h.commit_fast_gas(spent_femto);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutionEngineLimits, OpCode, ReferenceCounter, Script, ScriptBuilder};

    fn run_step_by_step(
        script: Script,
        rvcount: i32,
        limits: ExecutionEngineLimits,
    ) -> (VMState, Vec<StackItem>, u64) {
        let mut engine = ExecutionEngine::new_with_limits(None, ReferenceCounter::new(), limits);
        engine.load_script(script, rvcount, 0).expect("load");
        while engine.state() != VMState::HALT && engine.state() != VMState::FAULT {
            if engine.invocation_stack().is_empty() {
                break;
            }
            if let Err(err) = engine.execute_next() {
                engine.fault(err);
                break;
            }
        }
        (
            engine.state(),
            engine.result_stack().iter().cloned().collect(),
            engine.instructions_executed,
        )
    }

    fn assert_burst_matches_step_by_step(
        bytes: Vec<u8>,
        rvcount: i32,
        limits: ExecutionEngineLimits,
    ) {
        let script = Script::new(bytes, true).expect("valid script");
        let mut fast = ExecutionEngine::new_with_limits(None, ReferenceCounter::new(), limits);
        fast.load_script(script.clone(), rvcount, 0).expect("load");
        let fast_state = fast.execute();
        let fast_stack: Vec<StackItem> = fast.result_stack().iter().cloned().collect();
        let fast_insns = fast.instructions_executed;

        let (step_state, step_stack, step_insns) = run_step_by_step(script, rvcount, limits);
        assert_eq!(fast_state, step_state, "vm state mismatch");
        assert_eq!(fast_stack, step_stack, "stack mismatch");
        assert_eq!(fast_insns, step_insns, "instructions_executed mismatch");
    }

    #[test]
    fn fast_loop_new_opcodes_and_superinstructions_match_canonical_steps() {
        // 1. Arithmetic loop exercising LDLOC0+INC+DUP+STLOC0 and PUSHINT16+JMPLT fusions.
        let mut arith = ScriptBuilder::new();
        arith.emit_instruction(OpCode::INITSLOT, &[1, 0]);
        arith.emit_opcode(OpCode::PUSH0);
        arith.emit_opcode(OpCode::STLOC0);
        let loop_start = arith.len() as i32;
        arith.emit_opcode(OpCode::LDLOC0);
        arith.emit_opcode(OpCode::INC);
        arith.emit_opcode(OpCode::DUP);
        arith.emit_opcode(OpCode::STLOC0);
        arith.emit_push_int(50);
        let jmp_pos = arith.len() as i32;
        arith
            .emit_jump(OpCode::JMPLT, loop_start - jmp_pos)
            .unwrap();
        arith.emit_opcode(OpCode::LDLOC0);
        arith.emit_opcode(OpCode::RET);
        let arith_bytes = arith.to_array();
        assert_burst_matches_step_by_step(arith_bytes.clone(), 1, ExecutionEngineLimits::default());

        // Hit max_instructions mid-fusion and hit tight max_stack_size during DUP.
        for max_insns in [5, 6, 7, 8, 9, 10, 11, 15, 200] {
            let limits = ExecutionEngineLimits {
                max_instructions: max_insns,
                ..Default::default()
            };
            assert_burst_matches_step_by_step(arith_bytes.clone(), 1, limits);
        }
        let tight_stack = ExecutionEngineLimits {
            max_stack_size: 2,
            ..Default::default()
        };
        assert_burst_matches_step_by_step(arith_bytes, 1, tight_stack);

        // 2. PUSH0..16 + PUSH0..16 + ADD + DROP fusion + PUSHINT64 + PUSHDATA1 + ISNULL + EQUAL + NOTEQUAL + ASSERT.
        let mut ops = ScriptBuilder::new();
        for _ in 0..8 {
            ops.emit_opcode(OpCode::PUSH3);
            ops.emit_opcode(OpCode::PUSH9);
            ops.emit_opcode(OpCode::ADD);
            ops.emit_opcode(OpCode::DROP);
        }
        ops.emit_push_int(0x1234_5678_9abc_def0i64);
        ops.emit_push_int(0x1234_5678_9abc_def0i64);
        ops.emit_opcode(OpCode::EQUAL);
        ops.emit_opcode(OpCode::ASSERT);
        ops.emit_opcode(OpCode::PUSHNULL);
        ops.emit_opcode(OpCode::ISNULL);
        ops.emit_opcode(OpCode::ASSERT);
        ops.emit_opcode(OpCode::PUSHT);
        ops.emit_opcode(OpCode::PUSH1);
        ops.emit_opcode(OpCode::NOTEQUAL);
        ops.emit_opcode(OpCode::ASSERT);
        ops.emit_push(b"neo-rs-fast");
        ops.emit_opcode(OpCode::RET);
        let ops_bytes = ops.to_array();
        assert_burst_matches_step_by_step(ops_bytes.clone(), -1, ExecutionEngineLimits::default());

        let tight_item = ExecutionEngineLimits {
            max_item_size: 4,
            ..Default::default()
        };
        assert_burst_matches_step_by_step(ops_bytes, -1, tight_item);

        // 3. Standard accumulator loop exercising PUSH+LT+JMPIFNOT_L, LDLOC0+LDLOC1+ADD+STLOC0,
        //    LDLOC1+INC+STLOC1, and lazy packed table on Script::new_relaxed.
        let mut acc = ScriptBuilder::new();
        acc.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        acc.emit_opcode(OpCode::PUSH0);
        acc.emit_opcode(OpCode::STLOC0);
        acc.emit_opcode(OpCode::PUSH0);
        acc.emit_opcode(OpCode::STLOC1);
        let loop_start = acc.len() as i32;
        acc.emit_opcode(OpCode::LDLOC1);
        acc.emit_push_int(40);
        acc.emit_opcode(OpCode::LT);
        let j_pos = acc.len();
        acc.emit_instruction(OpCode::JMPIFNOT_L, &[0, 0, 0, 0]);
        acc.emit_opcode(OpCode::LDLOC0);
        acc.emit_opcode(OpCode::LDLOC1);
        acc.emit_opcode(OpCode::ADD);
        acc.emit_opcode(OpCode::STLOC0);
        acc.emit_opcode(OpCode::LDLOC1);
        acc.emit_opcode(OpCode::INC);
        acc.emit_opcode(OpCode::STLOC1);
        let back_pos = acc.len() as i32;
        acc.emit_jump(OpCode::JMP_L, loop_start - back_pos).unwrap();
        let loop_end = acc.len() as i32;
        let mut acc_bytes = acc.to_array();
        acc_bytes[j_pos + 1..j_pos + 5].copy_from_slice(&(loop_end - j_pos as i32).to_le_bytes());
        acc_bytes.push(OpCode::LDLOC0.byte());
        acc_bytes.push(OpCode::RET.byte());

        assert_burst_matches_step_by_step(acc_bytes.clone(), 1, ExecutionEngineLimits::default());
        for max_insns in [6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 25] {
            let limits = ExecutionEngineLimits {
                max_instructions: max_insns,
                ..Default::default()
            };
            assert_burst_matches_step_by_step(acc_bytes.clone(), 1, limits);
        }
        let tight_stack2 = ExecutionEngineLimits {
            max_stack_size: 3,
            ..Default::default()
        };
        assert_burst_matches_step_by_step(acc_bytes.clone(), 1, tight_stack2);

        // Relaxed script must lazily build its packed table and match canonical output.
        let relaxed = Script::new_relaxed(acc_bytes);
        let mut relaxed_eng = ExecutionEngine::new(None);
        relaxed_eng.load_script(relaxed, 1, 0).unwrap();
        assert_eq!(relaxed_eng.execute(), VMState::HALT);
        assert_eq!(
            relaxed_eng
                .result_stack()
                .peek(0)
                .unwrap()
                .as_int()
                .unwrap(),
            780.into()
        );
    }

    #[test]
    fn fast_loop_counted_loop_multibyte_push_immediates_match_canonical_steps() {
        // `PUSHINT16` immediates are three bytes and the packed table is indexed by
        // byte offset, so the counted-loop lookahead must skip the full immediate.
        let mut acc = ScriptBuilder::new();
        acc.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        acc.emit_opcode(OpCode::PUSH0);
        acc.emit_opcode(OpCode::STLOC0);
        acc.emit_opcode(OpCode::PUSH0);
        acc.emit_opcode(OpCode::STLOC1);
        let loop_start = acc.len() as i32;
        acc.emit_opcode(OpCode::LDLOC1);
        acc.emit_push_int(300);
        acc.emit_opcode(OpCode::LT);
        let j_pos = acc.len();
        acc.emit_instruction(OpCode::JMPIFNOT_L, &[0, 0, 0, 0]);
        acc.emit_opcode(OpCode::LDLOC0);
        acc.emit_opcode(OpCode::LDLOC1);
        acc.emit_opcode(OpCode::ADD);
        acc.emit_opcode(OpCode::STLOC0);
        acc.emit_opcode(OpCode::LDLOC1);
        acc.emit_opcode(OpCode::INC);
        acc.emit_opcode(OpCode::STLOC1);
        let back_pos = acc.len() as i32;
        acc.emit_jump(OpCode::JMP_L, loop_start - back_pos).unwrap();
        let loop_end = acc.len() as i32;
        let mut bytes = acc.to_array();
        bytes[j_pos + 1..j_pos + 5].copy_from_slice(&(loop_end - j_pos as i32).to_le_bytes());
        bytes.push(OpCode::LDLOC0.byte());
        bytes.push(OpCode::RET.byte());
        assert_eq!(bytes[loop_start as usize + 1], OpCode::PUSHINT16.byte());

        assert_burst_matches_step_by_step(bytes.clone(), 1, ExecutionEngineLimits::default());
        for max_insns in [12, 13, 14, 15, 16, 17, 25] {
            let limits = ExecutionEngineLimits {
                max_instructions: max_insns,
                ..Default::default()
            };
            assert_burst_matches_step_by_step(bytes.clone(), 1, limits);
        }
        let tight = ExecutionEngineLimits {
            max_stack_size: 3,
            ..Default::default()
        };
        assert_burst_matches_step_by_step(bytes, 1, tight);
    }

    #[test]
    fn fast_loop_mega_fusion_aliased_slots_match_canonical_steps() {
        // Case 1: the accumulator destination aliases the loop condition local.
        let mut alias_acc = ScriptBuilder::new();
        alias_acc.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        alias_acc.emit_opcode(OpCode::PUSH0);
        alias_acc.emit_opcode(OpCode::STLOC0);
        alias_acc.emit_opcode(OpCode::PUSH1);
        alias_acc.emit_opcode(OpCode::PUSH1);
        alias_acc.emit_opcode(OpCode::ADD);
        alias_acc.emit_opcode(OpCode::STLOC1);
        let loop_start = alias_acc.len() as i32;
        alias_acc.emit_opcode(OpCode::LDLOC1);
        alias_acc.emit_push_int(10);
        alias_acc.emit_opcode(OpCode::LT);
        let j_pos = alias_acc.len();
        alias_acc.emit_instruction(OpCode::JMPIFNOT_L, &[0, 0, 0, 0]);
        alias_acc.emit_opcode(OpCode::LDLOC0);
        alias_acc.emit_opcode(OpCode::LDLOC1);
        alias_acc.emit_opcode(OpCode::ADD);
        alias_acc.emit_opcode(OpCode::STLOC1);
        alias_acc.emit_opcode(OpCode::LDLOC0);
        alias_acc.emit_opcode(OpCode::INC);
        alias_acc.emit_opcode(OpCode::STLOC0);
        let back_pos = alias_acc.len() as i32;
        alias_acc
            .emit_jump(OpCode::JMP_L, loop_start - back_pos)
            .unwrap();
        let loop_end = alias_acc.len() as i32;
        let mut bytes = alias_acc.to_array();
        bytes[j_pos + 1..j_pos + 5].copy_from_slice(&(loop_end - j_pos as i32).to_le_bytes());
        bytes.push(OpCode::LDLOC1.byte());
        bytes.push(OpCode::RET.byte());
        assert_burst_matches_step_by_step(bytes.clone(), 1, ExecutionEngineLimits::default());
        for max_insns in [12, 13, 25] {
            let limits = ExecutionEngineLimits {
                max_instructions: max_insns,
                ..Default::default()
            };
            assert_burst_matches_step_by_step(bytes.clone(), 1, limits);
        }

        // Case 2: the loop counter aliases the loop condition local.
        let mut alias_count = ScriptBuilder::new();
        alias_count.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        alias_count.emit_opcode(OpCode::PUSH0);
        alias_count.emit_opcode(OpCode::STLOC0);
        alias_count.emit_opcode(OpCode::PUSH0);
        alias_count.emit_opcode(OpCode::STLOC1);
        let loop_start = alias_count.len() as i32;
        alias_count.emit_opcode(OpCode::LDLOC0);
        alias_count.emit_push_int(6);
        alias_count.emit_opcode(OpCode::LT);
        let j_pos = alias_count.len();
        alias_count.emit_instruction(OpCode::JMPIFNOT_L, &[0, 0, 0, 0]);
        alias_count.emit_opcode(OpCode::LDLOC1);
        alias_count.emit_opcode(OpCode::LDLOC0);
        alias_count.emit_opcode(OpCode::ADD);
        alias_count.emit_opcode(OpCode::STLOC1);
        alias_count.emit_opcode(OpCode::LDLOC0);
        alias_count.emit_opcode(OpCode::INC);
        alias_count.emit_opcode(OpCode::STLOC0);
        let back_pos = alias_count.len() as i32;
        alias_count
            .emit_jump(OpCode::JMP_L, loop_start - back_pos)
            .unwrap();
        let loop_end = alias_count.len() as i32;
        let mut bytes = alias_count.to_array();
        bytes[j_pos + 1..j_pos + 5].copy_from_slice(&(loop_end - j_pos as i32).to_le_bytes());
        bytes.push(OpCode::LDLOC1.byte());
        bytes.push(OpCode::RET.byte());
        assert_burst_matches_step_by_step(bytes.clone(), 1, ExecutionEngineLimits::default());
        for max_insns in [12, 13, 25] {
            let limits = ExecutionEngineLimits {
                max_instructions: max_insns,
                ..Default::default()
            };
            assert_burst_matches_step_by_step(bytes.clone(), 1, limits);
        }
    }

    #[test]
    fn fast_loop_pack_matches_canonical_steps() {
        let mut sb = ScriptBuilder::new();
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(1_000_000);
        sb.emit_push(&[0x11; 20]);
        sb.emit_push(&[0x22; 20]);
        sb.emit_opcode(OpCode::PUSH4);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_opcode(OpCode::PUSH0);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_opcode(OpCode::PUSH2);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_opcode(OpCode::RET);
        let bytes = sb.to_array();
        assert_burst_matches_step_by_step(bytes.clone(), 1, ExecutionEngineLimits::default());
        let tight = ExecutionEngineLimits {
            max_stack_size: 5,
            ..Default::default()
        };
        assert_burst_matches_step_by_step(bytes, 1, tight);
    }

    #[test]
    fn fast_loop_static_fields_match_canonical_steps() {
        // Basic scalar round-trip across LDSFLD0..6, STSFLD0..6, LDSFLD, STSFLD.
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSSLOT, &[9]);
        sb.emit_push_int(11);
        sb.emit_opcode(OpCode::STSFLD0);
        sb.emit_push_int(22);
        sb.emit_opcode(OpCode::STSFLD6);
        sb.emit_push_int(33);
        sb.emit_instruction(OpCode::STSFLD, &[8]);
        sb.emit_opcode(OpCode::LDSFLD0);
        sb.emit_opcode(OpCode::LDSFLD6);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_instruction(OpCode::LDSFLD, &[8]);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(sb.to_array(), 1, ExecutionEngineLimits::default());

        // Compound fallback preserves reference counting exactly.
        let mut compound = ScriptBuilder::new();
        compound.emit_instruction(OpCode::INITSSLOT, &[2]);
        compound.emit_opcode(OpCode::PUSH0);
        compound.emit_opcode(OpCode::PACK);
        compound.emit_opcode(OpCode::STSFLD0);
        compound.emit_opcode(OpCode::LDSFLD0);
        compound.emit_opcode(OpCode::PUSH1);
        compound.emit_opcode(OpCode::STSFLD1);
        compound.emit_opcode(OpCode::LDSFLD1);
        compound.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(compound.to_array(), 1, ExecutionEngineLimits::default());

        // Out-of-range static slot faults identically.
        let mut oob = ScriptBuilder::new();
        oob.emit_instruction(OpCode::INITSSLOT, &[1]);
        oob.emit_opcode(OpCode::LDSFLD1);
        oob.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(oob.to_array(), 1, ExecutionEngineLimits::default());
    }

    #[test]
    fn fast_loop_pushdata2_and_pick_match_canonical_steps() {
        let mut sb = ScriptBuilder::new();
        let mut payload = Vec::with_capacity(2 + 40);
        payload.extend_from_slice(&40u16.to_le_bytes());
        payload.extend_from_slice(&[0x5A; 40]);
        sb.emit_instruction(OpCode::PUSHDATA2, &payload);
        sb.emit_push_int(10);
        sb.emit_push_int(20);
        sb.emit_push_int(30);
        sb.emit_push_int(0);
        sb.emit_opcode(OpCode::PICK); // 30
        sb.emit_push_int(3);
        sb.emit_opcode(OpCode::PICK); // 10
        sb.emit_opcode(OpCode::ADD);
        sb.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(sb.to_array(), 1, ExecutionEngineLimits::default());

        // Compound target and negative/oob index fall back identically.
        let mut compound = ScriptBuilder::new();
        compound.emit_opcode(OpCode::PUSH0);
        compound.emit_opcode(OpCode::PACK);
        compound.emit_push_int(0);
        compound.emit_opcode(OpCode::PICK);
        compound.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(compound.to_array(), 1, ExecutionEngineLimits::default());

        let mut oob = ScriptBuilder::new();
        oob.emit_push_int(1);
        oob.emit_push_int(2);
        oob.emit_opcode(OpCode::PICK);
        oob.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(oob.to_array(), 1, ExecutionEngineLimits::default());
    }

    #[test]
    fn fast_loop_i128_bytestring_equal_and_initslot_match_canonical_steps() {
        // 1. DeFi 18-decimal i128 math + shifts + bitwise + comparisons + WITHIN + NZ.
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        sb.emit_push_int(1_000_000_000_000_000_000); // 10^18
        sb.emit_push_int(1_000_000_000_000_000_000); // 10^18
        sb.emit_opcode(OpCode::MUL); // 10^36 (Medium i128, zero BigInt alloc)
        sb.emit_opcode(OpCode::DUP);
        sb.emit_opcode(OpCode::STLOC0);
        sb.emit_opcode(OpCode::INC);
        sb.emit_opcode(OpCode::DEC);
        sb.emit_opcode(OpCode::DUP);
        sb.emit_opcode(OpCode::NZ);
        sb.emit_opcode(OpCode::DROP);
        sb.emit_push_int(1000);
        sb.emit_opcode(OpCode::DIV);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::LT);
        sb.emit_opcode(OpCode::DROP);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::NEGATE);
        sb.emit_opcode(OpCode::ABS);
        sb.emit_opcode(OpCode::SIGN);
        sb.emit_opcode(OpCode::DROP);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::INVERT);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::XOR);
        sb.emit_opcode(OpCode::DROP);
        sb.emit_push_int(-1);
        sb.emit_push_int(127);
        sb.emit_opcode(OpCode::SHL);
        sb.emit_opcode(OpCode::DUP);
        sb.emit_push_int(127);
        sb.emit_opcode(OpCode::SHR);
        sb.emit_opcode(OpCode::DROP);
        sb.emit_opcode(OpCode::STLOC1);
        sb.emit_opcode(OpCode::LDLOC1);
        sb.emit_opcode(OpCode::LDLOC1);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::WITHIN);
        sb.emit_opcode(OpCode::DROP);
        // ByteString EQUAL/NOTEQUAL (inline, shared >22B, mismatched types)
        sb.emit_push_bytes(&[0xAA; 20]);
        sb.emit_push_bytes(&[0xAA; 20]);
        sb.emit_opcode(OpCode::EQUAL);
        sb.emit_opcode(OpCode::DROP);
        sb.emit_push_bytes(&[0xBB; 32]);
        sb.emit_push_bytes(&[0xBC; 32]);
        sb.emit_opcode(OpCode::NOTEQUAL);
        sb.emit_opcode(OpCode::DROP);
        sb.emit_push_bytes(&[0xCC; 8]);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::EQUAL);
        sb.emit_opcode(OpCode::DROP);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(sb.to_array(), 1, ExecutionEngineLimits::default());

        // 2. Comparable size overflow and i128::MIN / -1 cleanly fall back.
        let mut over = ScriptBuilder::new();
        over.emit_push_bytes(&[0x01; 16]);
        over.emit_push_bytes(&[0x01; 16]);
        over.emit_opcode(OpCode::EQUAL);
        over.emit_opcode(OpCode::RET);
        let tight = ExecutionEngineLimits {
            max_comparable_size: 8,
            ..ExecutionEngineLimits::default()
        };
        assert_burst_matches_step_by_step(over.to_array(), 1, tight);

        let mut div_overflow = ScriptBuilder::new();
        div_overflow.emit_push_int(-1);
        div_overflow.emit_push_int(127);
        div_overflow.emit_opcode(OpCode::SHL); // i128::MIN
        div_overflow.emit_push_int(-1);
        div_overflow.emit_opcode(OpCode::DIV); // +2^127 (BigInt fallback)
        div_overflow.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(
            div_overflow.to_array(),
            1,
            ExecutionEngineLimits::default(),
        );

        // 3. INITSLOT with args & locals, plus double INITSLOT and 0,0 fallbacks.
        let mut with_args = ScriptBuilder::new();
        with_args.emit_push_int(42);
        with_args.emit_push_int(7);
        with_args.emit_instruction(OpCode::INITSLOT, &[1, 2]);
        with_args.emit_opcode(OpCode::LDARG0);
        with_args.emit_opcode(OpCode::LDARG1);
        with_args.emit_opcode(OpCode::ADD);
        with_args.emit_opcode(OpCode::STLOC0);
        with_args.emit_opcode(OpCode::LDLOC0);
        with_args.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(
            with_args.to_array(),
            1,
            ExecutionEngineLimits::default(),
        );

        let mut double_init = ScriptBuilder::new();
        double_init.emit_instruction(OpCode::INITSLOT, &[1, 0]);
        double_init.emit_instruction(OpCode::INITSLOT, &[1, 0]);
        double_init.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(
            double_init.to_array(),
            1,
            ExecutionEngineLimits::default(),
        );
    }

    #[test]
    fn fast_loop_superinstructions_match_canonical_steps() {
        // 1. BM-1 style compute loop exercising:
        //    - LDLOC + PUSH_INT + JMPGE_L (3-op compare+branch superinstruction)
        //    - LDLOC + PUSH_INT + MUL/ADD/MOD/SUB/AND/OR/XOR (3-op arithmetic superinstructions)
        //    - LDLOC + ADD/XOR (2-op local+binary superinstructions)
        //    - PUSH_INT + ADD/MUL/MOD (2-op push+binary superinstructions)
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSLOT, &[3, 0]);
        sb.emit_push_int(0);
        sb.emit_opcode(OpCode::STLOC0); // i = 0
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::STLOC1); // acc = 1
        sb.emit_push_int(7);
        sb.emit_opcode(OpCode::STLOC2); // mix = 7

        let loop_start = sb.len() as i32;
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_push_int(12);
        let jge_pos = sb.len();
        sb.emit_instruction(OpCode::JMPGE_L, &[0, 0, 0, 0]);

        // acc = ((acc * 3 + i) ^ (mix + 5)) % 997
        sb.emit_opcode(OpCode::LDLOC1);
        sb.emit_push_int(3);
        sb.emit_opcode(OpCode::MUL);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_opcode(OpCode::LDLOC2);
        sb.emit_push_int(5);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_opcode(OpCode::XOR);
        sb.emit_push_int(997);
        sb.emit_opcode(OpCode::MOD);
        sb.emit_opcode(OpCode::STLOC1);

        // mix = (mix + 11) & 255 | 1
        sb.emit_opcode(OpCode::LDLOC2);
        sb.emit_push_int(11);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_push_int(255);
        sb.emit_opcode(OpCode::AND);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::OR);
        sb.emit_opcode(OpCode::STLOC2);

        // i = i + 1
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_opcode(OpCode::STLOC0);

        let back_pos = sb.len() as i32;
        sb.emit_jump(OpCode::JMP_L, loop_start - back_pos).unwrap();
        let loop_end = sb.len() as i32;
        let mut loop_bytes = sb.to_array();
        loop_bytes[jge_pos + 1..jge_pos + 5]
            .copy_from_slice(&(loop_end - jge_pos as i32).to_le_bytes());
        loop_bytes.push(OpCode::LDLOC1.byte());
        loop_bytes.push(OpCode::RET.byte());

        assert_burst_matches_step_by_step(loop_bytes.clone(), 1, ExecutionEngineLimits::default());
        for max_insns in 1..=35 {
            assert_burst_matches_step_by_step(
                loop_bytes.clone(),
                1,
                ExecutionEngineLimits {
                    max_instructions: max_insns,
                    ..Default::default()
                },
            );
        }
        for max_stack in [1, 2, 3, 4] {
            assert_burst_matches_step_by_step(
                loop_bytes.clone(),
                1,
                ExecutionEngineLimits {
                    max_stack_size: max_stack,
                    ..Default::default()
                },
            );
        }

        // 2. Signed i64 overflow, div-by-zero, and non-integer fallback parity.
        let mut edge = ScriptBuilder::new();
        edge.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        edge.emit_push_int(i64::MAX);
        edge.emit_opcode(OpCode::STLOC0);
        edge.emit_push_int(i64::MIN);
        edge.emit_opcode(OpCode::STLOC1);
        // LDLOC0 + PUSH1 + ADD -> i64 overflow -> BigInt fallback
        edge.emit_opcode(OpCode::LDLOC0);
        edge.emit_push_int(1);
        edge.emit_opcode(OpCode::ADD);
        // LDLOC1 + PUSHM1 + SUB -> i64::MIN - (-1) = i64::MIN + 1 (fits)
        edge.emit_opcode(OpCode::LDLOC1);
        edge.emit_push_int(-1);
        edge.emit_opcode(OpCode::SUB);
        edge.emit_opcode(OpCode::ADD);
        // LDLOC1 + PUSHM1 + DIV -> i64::MIN / -1 -> BigInt fallback
        edge.emit_opcode(OpCode::LDLOC1);
        edge.emit_push_int(-1);
        edge.emit_opcode(OpCode::DIV);
        edge.emit_opcode(OpCode::ADD);
        // PUSHINT + i64 overflow on stack top
        edge.emit_push_int(i64::MAX);
        edge.emit_push_int(2);
        edge.emit_opcode(OpCode::MUL);
        edge.emit_opcode(OpCode::ADD);
        edge.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(edge.to_array(), 1, ExecutionEngineLimits::default());

        // 3. Divide-by-zero inside LDLOC + PUSH0 + DIV must fault identically.
        let mut div0 = ScriptBuilder::new();
        div0.emit_instruction(OpCode::INITSLOT, &[1, 0]);
        div0.emit_push_int(42);
        div0.emit_opcode(OpCode::STLOC0);
        div0.emit_opcode(OpCode::LDLOC0);
        div0.emit_push_int(0);
        div0.emit_opcode(OpCode::DIV);
        div0.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(div0.to_array(), 1, ExecutionEngineLimits::default());

        // 4. Non-integer local with LDLOC0 + PUSH1 + JMPGE must fault identically.
        let mut bad_cmp = ScriptBuilder::new();
        bad_cmp.emit_instruction(OpCode::INITSLOT, &[1, 0]);
        bad_cmp.emit_push_bytes(&[0x01; 40]); // > 32 bytes fails as_int
        bad_cmp.emit_opcode(OpCode::STLOC0);
        bad_cmp.emit_opcode(OpCode::LDLOC0);
        bad_cmp.emit_push_int(1);
        bad_cmp.emit_instruction(OpCode::JMPGE, &[2]);
        bad_cmp.emit_opcode(OpCode::RET);
        assert_burst_matches_step_by_step(bad_cmp.to_array(), 1, ExecutionEngineLimits::default());

        // 5. 4-op superinstructions: `PUSH_INT+STLOC`, `LDLOC+PUSH_INT+bin1+bin2`,
        //    `PUSH_INT+bin+STLOC`, `LDLOC+PUSH_INT+bin+STLOC`, and `LDLOC+INC+STLOC+JMP_L`
        //    including tight `max_instructions`, tight `max_stack_size`, and heap-value
        //    local overwrite safety (ByteString slot must fall back cleanly, never leak).
        let mut bm1 = ScriptBuilder::new();
        bm1.emit_instruction(OpCode::INITSLOT, &[3, 0]);
        bm1.emit_push_int(0);
        bm1.emit_opcode(OpCode::STLOC0); // PUSH_INT + STLOC0
        bm1.emit_push_int(1);
        bm1.emit_opcode(OpCode::STLOC1); // PUSH_INT + STLOC1
        bm1.emit_push_bytes(&[0x55; 40]); // heap ByteString in loc2
        bm1.emit_opcode(OpCode::STLOC2);
        let loop_ip = bm1.len() as i32;
        bm1.emit_opcode(OpCode::LDLOC0);
        bm1.emit_push_int(10);
        let jge_ip = bm1.len();
        bm1.emit_instruction(OpCode::JMPGE_L, &[0, 0, 0, 0]);
        bm1.emit_opcode(OpCode::LDLOC1);
        bm1.emit_push_int(31);
        bm1.emit_opcode(OpCode::MUL);
        bm1.emit_opcode(OpCode::LDLOC0);
        bm1.emit_opcode(OpCode::ADD);
        bm1.emit_opcode(OpCode::LDLOC0);
        bm1.emit_push_int(1);
        bm1.emit_opcode(OpCode::SHR);
        bm1.emit_opcode(OpCode::XOR); // LDLOC0 + PUSH1 + SHR + XOR
        bm1.emit_push_int(0x7FFF_FFFF);
        bm1.emit_opcode(OpCode::AND);
        bm1.emit_opcode(OpCode::STLOC1); // PUSHINT32 + AND + STLOC1
        // Overwrite heap-allocated loc2 with LDLOC0 + PUSH_INT + ADD + STLOC2 (must drop properly)
        bm1.emit_opcode(OpCode::LDLOC0);
        bm1.emit_push_int(9);
        bm1.emit_opcode(OpCode::ADD);
        bm1.emit_opcode(OpCode::STLOC2);
        // Loop counter increment + back-jump
        bm1.emit_opcode(OpCode::LDLOC0);
        bm1.emit_opcode(OpCode::INC);
        bm1.emit_opcode(OpCode::STLOC0);
        let back_ip = bm1.len() as i32;
        bm1.emit_jump(OpCode::JMP_L, loop_ip - back_ip).unwrap();
        let exit_ip = bm1.len() as i32;
        let mut bm1_bytes = bm1.to_array();
        bm1_bytes[jge_ip + 1..jge_ip + 5].copy_from_slice(&(exit_ip - jge_ip as i32).to_le_bytes());
        bm1_bytes.push(OpCode::LDLOC1.byte());
        bm1_bytes.push(OpCode::LDLOC2.byte());
        bm1_bytes.push(OpCode::ADD.byte());
        bm1_bytes.push(OpCode::RET.byte());

        assert_burst_matches_step_by_step(bm1_bytes.clone(), 1, ExecutionEngineLimits::default());
        for max_insns in 1..=40 {
            assert_burst_matches_step_by_step(
                bm1_bytes.clone(),
                1,
                ExecutionEngineLimits {
                    max_instructions: max_insns,
                    ..Default::default()
                },
            );
        }
        for max_stack in [1, 2, 3, 4] {
            assert_burst_matches_step_by_step(
                bm1_bytes.clone(),
                1,
                ExecutionEngineLimits {
                    max_stack_size: max_stack,
                    ..Default::default()
                },
            );
        }
    }
}
