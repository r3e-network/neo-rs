//! Fixed-width register-based IR lowering and deterministic interpreter for
//! NeoVM pure-primitive scripts (straight-line and structured branches/loops).
//!
//! Lowers contiguous stack-based sequences (`PUSH*`, integer/bitwise arithmetic,
//! boolean ops, comparisons, `DUP`/`DROP`/`SWAP`/`OVER`/`NIP`/`TUCK`/`ROT`,
//! `LDLOC*`/`STLOC*`, `LDARG*`/`STARG*`, `JMP`/`JMP_L`/`JMPIF`/`JMPIF_L`/
//! `JMPIFNOT`/`JMPIFNOT_L`, `NOP`, `RET`) into 3-address [`RegOp`] instructions
//! over fixed stack-slot virtual registers verified by static stack-depth
//! analysis. Exact original NeoVM instruction counts are tracked dynamically
//! with a hard `step_budget` so loops never run unboundedly and execution
//! matches the canonical NeoVM interpreter identically (falling back on any
//! unsupported op, stack-depth conflict, overflow, division by zero, or budget
//! exhaustion).
//!
//! Written in 100% safe Rust (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

use crate::interop_service::FAST_GAS_SLOW_OPCODE;
use crate::{Instruction, OpCode, Script};
use std::collections::{HashMap, VecDeque};

/// Zero-cost femtoGAS table used for hostless RegisterIR / JIT executions.
pub(crate) static ZERO_GAS_TABLE: [u64; 256] = [0; 256];

/// Maximum virtual registers allocated for a single lowered program.
pub const MAX_VIRTUAL_REGS: usize = 256;

/// Maximum local slots initialized by a leading `INITSLOT` instruction.
pub const MAX_INIT_LOCALS: usize = 16;

/// Default maximum original NeoVM instructions executed before falling back to
/// the canonical interpreter (protects loops against unbounded execution).
pub const DEFAULT_MAX_IR_STEPS: u64 = 100_000;

/// Virtual register index (`0..MAX_VIRTUAL_REGS`).
pub type Reg = u16;

/// Fixed-width register IR value matching NeoVM's primitive scalar subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegVal {
    /// Signed integer promoted to `i128` to avoid premature `i64` overflow.
    Int(i128),
    /// Boolean scalar.
    Bool(bool),
}

impl RegVal {
    #[inline]
    fn as_int(self) -> Option<i128> {
        match self {
            Self::Int(v) => Some(v),
            Self::Bool(b) => Some(i128::from(b)),
        }
    }

    #[inline]
    fn as_bool(self) -> bool {
        match self {
            Self::Bool(b) => b,
            Self::Int(v) => v != 0,
        }
    }
}

/// One 3-address register-IR instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegOp {
    /// Account for `count` original NeoVM instructions of `opcode` and abort to
    /// fallback if `step_budget` or `gas_budget` is exceeded (or `opcode` has
    /// `FAST_GAS_SLOW_OPCODE`).
    Step {
        /// Number of original NeoVM instructions represented.
        count: u32,
        /// Original NeoVM opcode byte for exact femtoGAS accounting.
        opcode: u8,
    },
    /// Load an immediate integer into `dst`.
    LoadConstInt {
        /// Destination register.
        dst: Reg,
        /// Immediate signed value.
        value: i128,
    },
    /// Load an immediate boolean into `dst`.
    LoadConstBool {
        /// Destination register.
        dst: Reg,
        /// Immediate boolean value.
        value: bool,
    },
    /// Copy `src` to `dst`.
    Move {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// Load local slot `slot` into `dst`.
    LoadLocal {
        /// Destination register.
        dst: Reg,
        /// Local slot index.
        slot: u8,
    },
    /// Store `src` into local slot `slot`.
    StoreLocal {
        /// Local slot index.
        slot: u8,
        /// Source register.
        src: Reg,
    },
    /// Load argument slot `slot` into `dst`.
    LoadArg {
        /// Destination register.
        dst: Reg,
        /// Argument slot index.
        slot: u8,
    },
    /// Store `src` into argument slot `slot`.
    StoreArg {
        /// Argument slot index.
        slot: u8,
        /// Source register.
        src: Reg,
    },
    /// `dst = a + b` (checked `i128`; returns `None` on overflow for VM fallback).
    Add {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a - b` (checked `i128`).
    Sub {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a * b` (checked `i128`).
    Mul {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a / b` (checked `i128`, truncating toward zero like C# `BigInteger`).
    Div {
        /// Destination register.
        dst: Reg,
        /// Dividend register.
        a: Reg,
        /// Divisor register.
        b: Reg,
    },
    /// `dst = a % b` (checked `i128`).
    Mod {
        /// Destination register.
        dst: Reg,
        /// Dividend register.
        a: Reg,
        /// Divisor register.
        b: Reg,
    },
    /// `dst = -src` (checked `i128`).
    Neg {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// `dst = src.abs()` (checked `i128`).
    Abs {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// `dst = src + 1` (checked `i128`).
    Inc {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// `dst = src - 1` (checked `i128`).
    Dec {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// `dst = !src` (logical boolean negation).
    BoolNot {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// `dst = a && b` (logical boolean AND).
    BoolAnd {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a || b` (logical boolean OR).
    BoolOr {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = src != 0` (numeric non-zero check).
    Nz {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// `dst = a & b` (two's-complement bitwise AND matching `BigInteger`).
    BitAnd {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a | b` (two's-complement bitwise OR matching `BigInteger`).
    BitOr {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a ^ b` (two's-complement bitwise XOR matching `BigInteger`).
    BitXor {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = !src` (two's-complement bitwise invert matching `BigInteger`).
    Invert {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// `dst = src.signum()` (`-1`, `0`, or `1`).
    Sign {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
    },
    /// `dst = a.min(b)`.
    Min {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a.max(b)`.
    Max {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a <= x && x < b`.
    Within {
        /// Destination register.
        dst: Reg,
        /// Candidate value register.
        x: Reg,
        /// Inclusive lower bound register.
        a: Reg,
        /// Exclusive upper bound register.
        b: Reg,
    },
    /// `dst = a == b` (strict NeoVM primitive equality: `Bool` never equals `Int`).
    Equal {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a != b` (strict NeoVM primitive inequality: `Bool` never equals `Int`).
    NotEqual {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a.as_int() == b.as_int()` (`NUMEQUAL`).
    NumEqual {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a.as_int() != b.as_int()` (`NUMNOTEQUAL`).
    NumNotEqual {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a < b`.
    Lt {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a <= b`.
    Le {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a > b`.
    Gt {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// `dst = a >= b`.
    Ge {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        a: Reg,
        /// Right operand register.
        b: Reg,
    },
    /// Unconditional branch to `target` index within `RegisterIrProgram::ops`.
    Jump {
        /// Target op index.
        target: u32,
    },
    /// Branch to `target` if `cond.as_bool()` is `true`.
    JumpIf {
        /// Condition register.
        cond: Reg,
        /// Target op index.
        target: u32,
    },
    /// Branch to `target` if `cond.as_bool()` is `false`.
    JumpIfNot {
        /// Condition register.
        cond: Reg,
        /// Target op index.
        target: u32,
    },
    /// Terminate the program cleanly (`RET` or implicit fallthrough at EOF).
    Ret,
}

/// Result produced by executing a lowered [`RegisterIrProgram`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterIrResult {
    /// Final evaluation stack values in bottom-to-top order.
    pub stack: Vec<RegVal>,
    /// Exact count of original NeoVM opcodes executed (including `NOP`/`JMP*`/explicit `RET`).
    pub neovm_instruction_count: u64,
}

/// Compiled register-IR representation of a pure-primitive NeoVM script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterIrProgram {
    /// Lowered 3-address operations.
    pub ops: Vec<RegOp>,
    /// Live virtual registers remaining on the evaluation stack at program exit.
    pub live_stack: Vec<Reg>,
    /// Highest register index count needed (`reg_count <= MAX_VIRTUAL_REGS`).
    pub reg_count: usize,
    /// Static count of reachable NeoVM instructions lowered (for straight-line diagnostics).
    pub neovm_instruction_count: u64,
    /// Whether any branch or loop instruction was lowered.
    pub has_branches: bool,
    /// Minimum local slots required if any `LoadLocal`/`StoreLocal` was lowered
    /// without a leading `INITSLOT`.
    pub min_locals: usize,
    /// Local slots allocated and zero-initialized by a leading `INITSLOT`
    /// (`0` when no leading `INITSLOT` is present; mutually exclusive with
    /// `min_locals`).
    pub init_locals: usize,
    /// Minimum arg slots required if any `LoadArg`/`StoreArg` was lowered.
    pub min_args: usize,
}

enum BranchKind {
    Unconditional,
    IfTrue,
    IfFalse,
}

struct ParsedInsn {
    ip: usize,
    insn: Instruction,
}

#[derive(Clone, Copy)]
struct StackEffect {
    pops: usize,
    pushes: usize,
    needs_scratch: bool,
}

fn stack_effect(op: OpCode) -> Option<StackEffect> {
    let e = match op {
        OpCode::NOP | OpCode::RET | OpCode::JMP | OpCode::JMP_L => StackEffect {
            pops: 0,
            pushes: 0,
            needs_scratch: false,
        },
        OpCode::PUSHM1
        | OpCode::PUSH0
        | OpCode::PUSH1
        | OpCode::PUSH2
        | OpCode::PUSH3
        | OpCode::PUSH4
        | OpCode::PUSH5
        | OpCode::PUSH6
        | OpCode::PUSH7
        | OpCode::PUSH8
        | OpCode::PUSH9
        | OpCode::PUSH10
        | OpCode::PUSH11
        | OpCode::PUSH12
        | OpCode::PUSH13
        | OpCode::PUSH14
        | OpCode::PUSH15
        | OpCode::PUSH16
        | OpCode::PUSHINT8
        | OpCode::PUSHINT16
        | OpCode::PUSHINT32
        | OpCode::PUSHINT64
        | OpCode::PUSHT
        | OpCode::PUSHF
        | OpCode::LDLOC0
        | OpCode::LDLOC1
        | OpCode::LDLOC2
        | OpCode::LDLOC3
        | OpCode::LDLOC4
        | OpCode::LDLOC5
        | OpCode::LDLOC6
        | OpCode::LDLOC
        | OpCode::LDARG0
        | OpCode::LDARG1
        | OpCode::LDARG2
        | OpCode::LDARG3
        | OpCode::LDARG4
        | OpCode::LDARG5
        | OpCode::LDARG6
        | OpCode::LDARG => StackEffect {
            pops: 0,
            pushes: 1,
            needs_scratch: false,
        },
        OpCode::DUP => StackEffect {
            pops: 1,
            pushes: 2,
            needs_scratch: false,
        },
        OpCode::DROP
        | OpCode::STLOC0
        | OpCode::STLOC1
        | OpCode::STLOC2
        | OpCode::STLOC3
        | OpCode::STLOC4
        | OpCode::STLOC5
        | OpCode::STLOC6
        | OpCode::STLOC
        | OpCode::STARG0
        | OpCode::STARG1
        | OpCode::STARG2
        | OpCode::STARG3
        | OpCode::STARG4
        | OpCode::STARG5
        | OpCode::STARG6
        | OpCode::STARG
        | OpCode::JMPIF
        | OpCode::JMPIF_L
        | OpCode::JMPIFNOT
        | OpCode::JMPIFNOT_L => StackEffect {
            pops: 1,
            pushes: 0,
            needs_scratch: false,
        },
        OpCode::SWAP => StackEffect {
            pops: 2,
            pushes: 2,
            needs_scratch: true,
        },
        OpCode::OVER | OpCode::TUCK => StackEffect {
            pops: 2,
            pushes: 3,
            needs_scratch: false,
        },
        OpCode::NIP
        | OpCode::ADD
        | OpCode::SUB
        | OpCode::MUL
        | OpCode::DIV
        | OpCode::MOD
        | OpCode::AND
        | OpCode::OR
        | OpCode::XOR
        | OpCode::BOOLAND
        | OpCode::BOOLOR
        | OpCode::MIN
        | OpCode::MAX
        | OpCode::EQUAL
        | OpCode::NOTEQUAL
        | OpCode::NUMEQUAL
        | OpCode::NUMNOTEQUAL
        | OpCode::LT
        | OpCode::LE
        | OpCode::GT
        | OpCode::GE => StackEffect {
            pops: 2,
            pushes: 1,
            needs_scratch: false,
        },
        OpCode::ROT => StackEffect {
            pops: 3,
            pushes: 3,
            needs_scratch: true,
        },
        OpCode::WITHIN => StackEffect {
            pops: 3,
            pushes: 1,
            needs_scratch: false,
        },
        OpCode::NEGATE
        | OpCode::ABS
        | OpCode::INC
        | OpCode::DEC
        | OpCode::SIGN
        | OpCode::INVERT
        | OpCode::NZ
        | OpCode::NOT => StackEffect {
            pops: 1,
            pushes: 1,
            needs_scratch: false,
        },
        _ => return None,
    };
    Some(e)
}

fn local_slot_op(op: OpCode, operand: &[u8]) -> Option<(usize, bool)> {
    match op {
        OpCode::LDLOC0
        | OpCode::LDLOC1
        | OpCode::LDLOC2
        | OpCode::LDLOC3
        | OpCode::LDLOC4
        | OpCode::LDLOC5
        | OpCode::LDLOC6 => Some((usize::from(op.byte() - OpCode::LDLOC0.byte()), false)),
        OpCode::LDLOC => Some((usize::from(*operand.first()?), false)),
        OpCode::STLOC0
        | OpCode::STLOC1
        | OpCode::STLOC2
        | OpCode::STLOC3
        | OpCode::STLOC4
        | OpCode::STLOC5
        | OpCode::STLOC6 => Some((usize::from(op.byte() - OpCode::STLOC0.byte()), true)),
        OpCode::STLOC => Some((usize::from(*operand.first()?), true)),
        _ => None,
    }
}

fn is_arg_slot_op(op: OpCode) -> bool {
    matches!(
        op,
        OpCode::LDARG0
            | OpCode::LDARG1
            | OpCode::LDARG2
            | OpCode::LDARG3
            | OpCode::LDARG4
            | OpCode::LDARG5
            | OpCode::LDARG6
            | OpCode::LDARG
            | OpCode::STARG0
            | OpCode::STARG1
            | OpCode::STARG2
            | OpCode::STARG3
            | OpCode::STARG4
            | OpCode::STARG5
            | OpCode::STARG6
            | OpCode::STARG
    )
}

fn branch_info(op: OpCode, insn: &Instruction, ip: usize) -> Option<(BranchKind, isize)> {
    let (kind, offset) = match op {
        OpCode::JMP => (BranchKind::Unconditional, isize::from(insn.token_i8())),
        OpCode::JMP_L => (
            BranchKind::Unconditional,
            isize::try_from(insn.token_i32()).ok()?,
        ),
        OpCode::JMPIF => (BranchKind::IfTrue, isize::from(insn.token_i8())),
        OpCode::JMPIF_L => (BranchKind::IfTrue, isize::try_from(insn.token_i32()).ok()?),
        OpCode::JMPIFNOT => (BranchKind::IfFalse, isize::from(insn.token_i8())),
        OpCode::JMPIFNOT_L => (BranchKind::IfFalse, isize::try_from(insn.token_i32()).ok()?),
        _ => return None,
    };
    let target_ip = ip.checked_add_signed(offset)?;
    Some((kind, target_ip as isize))
}

impl RegisterIrProgram {
    /// Attempts to lower a pure-primitive NeoVM `script` (straight-line or with
    /// structured forward/backward jumps) into register IR.
    ///
    /// Returns `None` on any unsupported opcode, misaligned jump target, stack
    /// underflow, conflicting merge/exit stack depth, or register ceiling breach
    /// so execution falls back identically to the canonical NeoVM interpreter.
    #[must_use]
    pub fn lower(script: &Script) -> Option<Self> {
        let bytes = script.as_bytes();
        if bytes.is_empty() {
            return None;
        }

        // Phase 1: parse instructions and build ip -> index map.
        // Allow a single leading `INITSLOT [locals, 0]` (`1 <= locals <= MAX_INIT_LOCALS`)
        // to support method bodies; reject `INITSLOT` anywhere else.
        let mut insns = Vec::new();
        let mut ip_to_idx = HashMap::new();
        let mut ip = 0usize;
        let mut init_locals = 0usize;
        while ip < bytes.len() {
            let insn = Instruction::parse(bytes, ip).ok()?;
            let len = insn.size();
            let op = insn.opcode();
            if ip == 0 && op == OpCode::INITSLOT {
                let operand = insn.operand();
                if operand.len() != 2 {
                    return None;
                }
                let local_count = usize::from(operand[0]);
                let arg_count = usize::from(operand[1]);
                if local_count == 0 || local_count > MAX_INIT_LOCALS || arg_count != 0 {
                    return None;
                }
                init_locals = local_count;
            } else {
                let _ = stack_effect(op)?;
            }
            ip_to_idx.insert(ip, insns.len());
            insns.push(ParsedInsn { ip, insn });
            ip = ip.checked_add(len)?;
        }
        let eof_idx = insns.len();

        // Phase 2: forward worklist verifying uniform stack depth at every
        // reachable instruction, merge point, and exit (`RET` or EOF), plus
        // definite initialization of every `INITSLOT`-allocated local before
        // any read (since NeoVM initializes locals to `Null`).
        let mut entry_depth: Vec<Option<usize>> = vec![None; insns.len()];
        let mut entry_init_mask: Vec<Option<u16>> = vec![None; insns.len()];
        let mut queue = VecDeque::new();
        let mut exit_depth: Option<usize> = None;
        let mut max_depth = 0usize;
        let mut uses_scratch = false;
        let mut has_branches = false;
        let mut record_exit = |d: usize| -> bool {
            match exit_depth {
                None => {
                    exit_depth = Some(d);
                    true
                }
                Some(prev) => prev == d,
            }
        };

        if init_locals > 0 {
            if eof_idx == 1 {
                if !record_exit(0) {
                    return None;
                }
            } else {
                entry_depth[1] = Some(0);
                entry_init_mask[1] = Some(0);
                queue.push_back(1usize);
            }
        } else {
            entry_depth[0] = Some(0);
            entry_init_mask[0] = Some(0);
            queue.push_back(0usize);
        }

        while let Some(idx) = queue.pop_front() {
            let d_in = entry_depth[idx]?;
            let mask_in = entry_init_mask[idx]?;
            let item = &insns[idx];
            let op = item.insn.opcode();
            // Reject any branch targeting the leading `INITSLOT` as well as any
            // unsupported opcode.
            let eff = stack_effect(op)?;
            if d_in < eff.pops {
                return None;
            }
            let d_out = (d_in - eff.pops).checked_add(eff.pushes)?;
            max_depth = max_depth.max(d_in).max(d_out);
            if eff.needs_scratch {
                uses_scratch = true;
            }

            let mut mask_out = mask_in;
            if init_locals > 0 {
                if is_arg_slot_op(op) {
                    return None;
                }
                if let Some((slot, is_store)) = local_slot_op(op, item.insn.operand()) {
                    if slot >= init_locals {
                        return None;
                    }
                    if is_store {
                        mask_out |= 1u16 << slot;
                    } else if (mask_in & (1u16 << slot)) == 0 {
                        return None;
                    }
                }
            }

            if op == OpCode::RET {
                if !record_exit(d_out) {
                    return None;
                }
                continue;
            }

            if let Some((kind, target_ip_signed)) = branch_info(op, &item.insn, item.ip) {
                has_branches = true;
                let target_ip = usize::try_from(target_ip_signed).ok()?;
                if target_ip == bytes.len() {
                    if !record_exit(d_out) {
                        return None;
                    }
                } else {
                    let target_idx = *ip_to_idx.get(&target_ip)?;
                    match (entry_depth[target_idx], entry_init_mask[target_idx]) {
                        (None, _) => {
                            entry_depth[target_idx] = Some(d_out);
                            entry_init_mask[target_idx] = Some(mask_out);
                            queue.push_back(target_idx);
                        }
                        (Some(prev_d), Some(prev_m)) if prev_d == d_out => {
                            let next_m = prev_m & mask_out;
                            if next_m != prev_m {
                                entry_init_mask[target_idx] = Some(next_m);
                                queue.push_back(target_idx);
                            }
                        }
                        _ => return None,
                    }
                }
                if matches!(kind, BranchKind::Unconditional) {
                    continue;
                }
            }

            let next_idx = idx + 1;
            if next_idx == eof_idx {
                if !record_exit(d_out) {
                    return None;
                }
            } else {
                match (entry_depth[next_idx], entry_init_mask[next_idx]) {
                    (None, _) => {
                        entry_depth[next_idx] = Some(d_out);
                        entry_init_mask[next_idx] = Some(mask_out);
                        queue.push_back(next_idx);
                    }
                    (Some(prev_d), Some(prev_m)) if prev_d == d_out => {
                        let next_m = prev_m & mask_out;
                        if next_m != prev_m {
                            entry_init_mask[next_idx] = Some(next_m);
                            queue.push_back(next_idx);
                        }
                    }
                    _ => return None,
                }
            }
        }

        let final_exit_depth = exit_depth?;
        let scratch_reg_usize = max_depth;
        let reg_count = max_depth.checked_add(usize::from(uses_scratch))?;
        if reg_count > MAX_VIRTUAL_REGS {
            return None;
        }
        let scratch = scratch_reg_usize as Reg;

        // Phase 3: emit fixed stack-slot register ops for reachable instructions
        // and record jump patch sites.
        let mut ops: Vec<RegOp> = Vec::with_capacity(insns.len() * 2 + 1);
        let mut insn_entry_op: Vec<Option<u32>> = vec![None; insns.len()];
        let mut patches: Vec<(usize, usize)> = Vec::new(); // (op_idx, target_insn_idx_or_eof)
        let mut min_locals = 0usize;
        let mut min_args = 0usize;
        let mut reachable_count = 0u64;

        if init_locals > 0 {
            insn_entry_op[0] = Some(0);
            reachable_count = 1;
            ops.push(RegOp::Step {
                count: 1,
                opcode: OpCode::INITSLOT.byte(),
            });
        }

        for (idx, item) in insns.iter().enumerate() {
            let Some(d_in) = entry_depth[idx] else {
                continue;
            };
            let op_start = u32::try_from(ops.len()).ok()?;
            insn_entry_op[idx] = Some(op_start);
            reachable_count = reachable_count.checked_add(1)?;
            let op = item.insn.opcode();
            ops.push(RegOp::Step {
                count: 1,
                opcode: op.byte(),
            });

            let operand = item.insn.operand();
            match op {
                OpCode::NOP => {}
                OpCode::PUSHM1 => {
                    ops.push(RegOp::LoadConstInt {
                        dst: d_in as Reg,
                        value: -1,
                    });
                }
                OpCode::PUSH0
                | OpCode::PUSH1
                | OpCode::PUSH2
                | OpCode::PUSH3
                | OpCode::PUSH4
                | OpCode::PUSH5
                | OpCode::PUSH6
                | OpCode::PUSH7
                | OpCode::PUSH8
                | OpCode::PUSH9
                | OpCode::PUSH10
                | OpCode::PUSH11
                | OpCode::PUSH12
                | OpCode::PUSH13
                | OpCode::PUSH14
                | OpCode::PUSH15
                | OpCode::PUSH16 => {
                    let value = i128::from(op.byte() - OpCode::PUSH0.byte());
                    ops.push(RegOp::LoadConstInt {
                        dst: d_in as Reg,
                        value,
                    });
                }
                OpCode::PUSHINT8 | OpCode::PUSHINT16 | OpCode::PUSHINT32 | OpCode::PUSHINT64 => {
                    let value = match op {
                        OpCode::PUSHINT8 => i128::from(i8::from_le_bytes(operand.try_into().ok()?)),
                        OpCode::PUSHINT16 => {
                            i128::from(i16::from_le_bytes(operand.try_into().ok()?))
                        }
                        OpCode::PUSHINT32 => {
                            i128::from(i32::from_le_bytes(operand.try_into().ok()?))
                        }
                        OpCode::PUSHINT64 => {
                            i128::from(i64::from_le_bytes(operand.try_into().ok()?))
                        }
                        _ => unreachable!(),
                    };
                    ops.push(RegOp::LoadConstInt {
                        dst: d_in as Reg,
                        value,
                    });
                }
                OpCode::PUSHT => ops.push(RegOp::LoadConstBool {
                    dst: d_in as Reg,
                    value: true,
                }),
                OpCode::PUSHF => ops.push(RegOp::LoadConstBool {
                    dst: d_in as Reg,
                    value: false,
                }),
                OpCode::DUP => ops.push(RegOp::Move {
                    dst: d_in as Reg,
                    src: (d_in - 1) as Reg,
                }),
                OpCode::DROP => {}
                OpCode::SWAP => {
                    let top = (d_in - 1) as Reg;
                    let second = (d_in - 2) as Reg;
                    ops.push(RegOp::Move {
                        dst: scratch,
                        src: top,
                    });
                    ops.push(RegOp::Move {
                        dst: top,
                        src: second,
                    });
                    ops.push(RegOp::Move {
                        dst: second,
                        src: scratch,
                    });
                }
                OpCode::OVER => ops.push(RegOp::Move {
                    dst: d_in as Reg,
                    src: (d_in - 2) as Reg,
                }),
                OpCode::NIP => ops.push(RegOp::Move {
                    dst: (d_in - 2) as Reg,
                    src: (d_in - 1) as Reg,
                }),
                OpCode::TUCK => {
                    let top = (d_in - 1) as Reg;
                    let second = (d_in - 2) as Reg;
                    let new_top = d_in as Reg;
                    ops.push(RegOp::Move {
                        dst: new_top,
                        src: top,
                    });
                    ops.push(RegOp::Move {
                        dst: top,
                        src: second,
                    });
                    ops.push(RegOp::Move {
                        dst: second,
                        src: new_top,
                    });
                }
                OpCode::ROT => {
                    let a = (d_in - 3) as Reg;
                    let b = (d_in - 2) as Reg;
                    let c = (d_in - 1) as Reg;
                    ops.push(RegOp::Move {
                        dst: scratch,
                        src: a,
                    });
                    ops.push(RegOp::Move { dst: a, src: b });
                    ops.push(RegOp::Move { dst: b, src: c });
                    ops.push(RegOp::Move {
                        dst: c,
                        src: scratch,
                    });
                }
                OpCode::LDLOC0
                | OpCode::LDLOC1
                | OpCode::LDLOC2
                | OpCode::LDLOC3
                | OpCode::LDLOC4
                | OpCode::LDLOC5
                | OpCode::LDLOC6 => {
                    let slot = op.byte() - OpCode::LDLOC0.byte();
                    if init_locals == 0 {
                        min_locals = min_locals.max(usize::from(slot) + 1);
                    }
                    ops.push(RegOp::LoadLocal {
                        dst: d_in as Reg,
                        slot,
                    });
                }
                OpCode::LDLOC => {
                    let slot = *operand.first()?;
                    if init_locals == 0 {
                        min_locals = min_locals.max(usize::from(slot) + 1);
                    }
                    ops.push(RegOp::LoadLocal {
                        dst: d_in as Reg,
                        slot,
                    });
                }
                OpCode::STLOC0
                | OpCode::STLOC1
                | OpCode::STLOC2
                | OpCode::STLOC3
                | OpCode::STLOC4
                | OpCode::STLOC5
                | OpCode::STLOC6 => {
                    let slot = op.byte() - OpCode::STLOC0.byte();
                    if init_locals == 0 {
                        min_locals = min_locals.max(usize::from(slot) + 1);
                    }
                    ops.push(RegOp::StoreLocal {
                        slot,
                        src: (d_in - 1) as Reg,
                    });
                }
                OpCode::STLOC => {
                    let slot = *operand.first()?;
                    if init_locals == 0 {
                        min_locals = min_locals.max(usize::from(slot) + 1);
                    }
                    ops.push(RegOp::StoreLocal {
                        slot,
                        src: (d_in - 1) as Reg,
                    });
                }
                OpCode::LDARG0
                | OpCode::LDARG1
                | OpCode::LDARG2
                | OpCode::LDARG3
                | OpCode::LDARG4
                | OpCode::LDARG5
                | OpCode::LDARG6 => {
                    let slot = op.byte() - OpCode::LDARG0.byte();
                    min_args = min_args.max(usize::from(slot) + 1);
                    ops.push(RegOp::LoadArg {
                        dst: d_in as Reg,
                        slot,
                    });
                }
                OpCode::LDARG => {
                    let slot = *operand.first()?;
                    min_args = min_args.max(usize::from(slot) + 1);
                    ops.push(RegOp::LoadArg {
                        dst: d_in as Reg,
                        slot,
                    });
                }
                OpCode::STARG0
                | OpCode::STARG1
                | OpCode::STARG2
                | OpCode::STARG3
                | OpCode::STARG4
                | OpCode::STARG5
                | OpCode::STARG6 => {
                    let slot = op.byte() - OpCode::STARG0.byte();
                    min_args = min_args.max(usize::from(slot) + 1);
                    ops.push(RegOp::StoreArg {
                        slot,
                        src: (d_in - 1) as Reg,
                    });
                }
                OpCode::STARG => {
                    let slot = *operand.first()?;
                    min_args = min_args.max(usize::from(slot) + 1);
                    ops.push(RegOp::StoreArg {
                        slot,
                        src: (d_in - 1) as Reg,
                    });
                }
                OpCode::ADD
                | OpCode::SUB
                | OpCode::MUL
                | OpCode::DIV
                | OpCode::MOD
                | OpCode::AND
                | OpCode::OR
                | OpCode::XOR
                | OpCode::BOOLAND
                | OpCode::BOOLOR
                | OpCode::MIN
                | OpCode::MAX
                | OpCode::EQUAL
                | OpCode::NOTEQUAL
                | OpCode::NUMEQUAL
                | OpCode::NUMNOTEQUAL
                | OpCode::LT
                | OpCode::LE
                | OpCode::GT
                | OpCode::GE => {
                    let a = (d_in - 2) as Reg;
                    let b = (d_in - 1) as Reg;
                    let dst = a;
                    let reg_op = match op {
                        OpCode::ADD => RegOp::Add { dst, a, b },
                        OpCode::SUB => RegOp::Sub { dst, a, b },
                        OpCode::MUL => RegOp::Mul { dst, a, b },
                        OpCode::DIV => RegOp::Div { dst, a, b },
                        OpCode::MOD => RegOp::Mod { dst, a, b },
                        OpCode::AND => RegOp::BitAnd { dst, a, b },
                        OpCode::OR => RegOp::BitOr { dst, a, b },
                        OpCode::XOR => RegOp::BitXor { dst, a, b },
                        OpCode::BOOLAND => RegOp::BoolAnd { dst, a, b },
                        OpCode::BOOLOR => RegOp::BoolOr { dst, a, b },
                        OpCode::MIN => RegOp::Min { dst, a, b },
                        OpCode::MAX => RegOp::Max { dst, a, b },
                        OpCode::EQUAL => RegOp::Equal { dst, a, b },
                        OpCode::NOTEQUAL => RegOp::NotEqual { dst, a, b },
                        OpCode::NUMEQUAL => RegOp::NumEqual { dst, a, b },
                        OpCode::NUMNOTEQUAL => RegOp::NumNotEqual { dst, a, b },
                        OpCode::LT => RegOp::Lt { dst, a, b },
                        OpCode::LE => RegOp::Le { dst, a, b },
                        OpCode::GT => RegOp::Gt { dst, a, b },
                        OpCode::GE => RegOp::Ge { dst, a, b },
                        _ => unreachable!(),
                    };
                    ops.push(reg_op);
                }
                OpCode::WITHIN => {
                    let x = (d_in - 3) as Reg;
                    let a = (d_in - 2) as Reg;
                    let b = (d_in - 1) as Reg;
                    ops.push(RegOp::Within { dst: x, x, a, b });
                }
                OpCode::NEGATE
                | OpCode::ABS
                | OpCode::INC
                | OpCode::DEC
                | OpCode::SIGN
                | OpCode::INVERT
                | OpCode::NZ
                | OpCode::NOT => {
                    let src = (d_in - 1) as Reg;
                    let dst = src;
                    let reg_op = match op {
                        OpCode::NEGATE => RegOp::Neg { dst, src },
                        OpCode::ABS => RegOp::Abs { dst, src },
                        OpCode::INC => RegOp::Inc { dst, src },
                        OpCode::DEC => RegOp::Dec { dst, src },
                        OpCode::SIGN => RegOp::Sign { dst, src },
                        OpCode::INVERT => RegOp::Invert { dst, src },
                        OpCode::NZ => RegOp::Nz { dst, src },
                        OpCode::NOT => RegOp::BoolNot { dst, src },
                        _ => unreachable!(),
                    };
                    ops.push(reg_op);
                }
                OpCode::JMP
                | OpCode::JMP_L
                | OpCode::JMPIF
                | OpCode::JMPIF_L
                | OpCode::JMPIFNOT
                | OpCode::JMPIFNOT_L => {
                    let (kind, target_ip_signed) = branch_info(op, &item.insn, item.ip)?;
                    let target_ip = usize::try_from(target_ip_signed).ok()?;
                    let target_insn_idx = if target_ip == bytes.len() {
                        eof_idx
                    } else {
                        *ip_to_idx.get(&target_ip)?
                    };
                    let patch_idx = ops.len();
                    match kind {
                        BranchKind::Unconditional => ops.push(RegOp::Jump { target: 0 }),
                        BranchKind::IfTrue => ops.push(RegOp::JumpIf {
                            cond: (d_in - 1) as Reg,
                            target: 0,
                        }),
                        BranchKind::IfFalse => ops.push(RegOp::JumpIfNot {
                            cond: (d_in - 1) as Reg,
                            target: 0,
                        }),
                    }
                    patches.push((patch_idx, target_insn_idx));
                }
                OpCode::RET => ops.push(RegOp::Ret),
                _ => return None,
            }

            // If this instruction falls through into an unreachable instruction
            // (skipped during emission), jump directly to the next reachable one.
            if op != OpCode::RET && !matches!(op, OpCode::JMP | OpCode::JMP_L) {
                if idx + 1 == eof_idx {
                    let patch_idx = ops.len();
                    ops.push(RegOp::Jump { target: 0 });
                    patches.push((patch_idx, eof_idx));
                } else if entry_depth[idx + 1].is_none() {
                    return None;
                }
            }
        }

        // Single shared implicit-RET exit op at EOF (counts 0 extra NeoVM steps).
        let eof_op = u32::try_from(ops.len()).ok()?;
        ops.push(RegOp::Ret);

        for (patch_idx, target_insn_idx) in patches {
            let target_op = if target_insn_idx == eof_idx {
                eof_op
            } else {
                insn_entry_op[target_insn_idx]?
            };
            match &mut ops[patch_idx] {
                RegOp::Jump { target }
                | RegOp::JumpIf { target, .. }
                | RegOp::JumpIfNot { target, .. } => {
                    *target = target_op;
                }
                _ => return None,
            }
        }

        let live_stack = (0..final_exit_depth).map(|i| i as Reg).collect();
        Some(Self {
            ops,
            live_stack,
            reg_count,
            neovm_instruction_count: reachable_count,
            has_branches,
            min_locals,
            init_locals,
            min_args,
        })
    }

    /// Executes the lowered register-IR program against optional `locals` and
    /// `args` using [`DEFAULT_MAX_IR_STEPS`] as the dynamic instruction budget.
    #[must_use]
    pub fn execute(&self, locals: &mut [RegVal], args: &mut [RegVal]) -> Option<RegisterIrResult> {
        self.execute_with_budget(locals, args, DEFAULT_MAX_IR_STEPS)
    }

    /// Returns `true` when every reachable opcode in this program has a static
    /// (non-[`FAST_GAS_SLOW_OPCODE`]) entry in `opcode_femto`.
    #[must_use]
    pub fn all_opcodes_fast_priced(&self, opcode_femto: &[u64; 256]) -> bool {
        self.ops.iter().all(|op| match *op {
            RegOp::Step { opcode, .. } => opcode_femto[opcode as usize] != FAST_GAS_SLOW_OPCODE,
            _ => true,
        })
    }

    /// Executes the lowered register-IR program enforcing an exact dynamic
    /// `step_budget` on original NeoVM instructions executed.
    ///
    /// Returns `None` on overflow, division by zero, missing slot, or budget
    /// exhaustion so the caller falls back identically to the canonical NeoVM
    /// interpreter.
    #[must_use]
    pub fn execute_with_budget(
        &self,
        locals: &mut [RegVal],
        args: &mut [RegVal],
        step_budget: u64,
    ) -> Option<RegisterIrResult> {
        let (res, _gas) =
            self.execute_with_budget_and_gas(locals, args, step_budget, &ZERO_GAS_TABLE, u64::MAX)?;
        Some(res)
    }

    /// Executes the lowered register-IR program enforcing both `step_budget`
    /// and exact per-opcode femtoGAS `gas_budget` against `opcode_femto`.
    ///
    /// Returns `Some((result, spent_femto))` on exact completion, or `None` on
    /// any slow opcode, overflow, division by zero, missing slot, or budget
    /// exhaustion so the host falls back seamlessly to the canonical interpreter.
    #[must_use]
    pub fn execute_with_budget_and_gas(
        &self,
        locals: &mut [RegVal],
        args: &mut [RegVal],
        step_budget: u64,
        opcode_femto: &[u64; 256],
        gas_budget: u64,
    ) -> Option<(RegisterIrResult, u64)> {
        if self.init_locals > MAX_INIT_LOCALS
            || (self.init_locals > 0 && self.min_locals > 0)
            || locals.len() < self.min_locals
            || args.len() < self.min_args
        {
            return None;
        }
        let mut init_locals_buf = [RegVal::Int(0); MAX_INIT_LOCALS];
        let locals: &mut [RegVal] = if self.init_locals > 0 {
            &mut init_locals_buf[..self.init_locals]
        } else {
            locals
        };
        let mut regs = [RegVal::Int(0); MAX_VIRTUAL_REGS];
        debug_assert!(self.reg_count <= MAX_VIRTUAL_REGS);

        let mut pc = 0usize;
        let mut steps = 0u64;
        let mut gas = 0u64;
        while let Some(&op) = self.ops.get(pc) {
            pc += 1;
            match op {
                RegOp::Step { count, opcode } => {
                    let count_u64 = u64::from(count);
                    steps = steps.checked_add(count_u64)?;
                    if steps > step_budget {
                        return None;
                    }
                    let op_cost = opcode_femto[opcode as usize];
                    if op_cost == FAST_GAS_SLOW_OPCODE {
                        return None;
                    }
                    let step_gas = if count == 1 {
                        op_cost
                    } else {
                        op_cost.checked_mul(count_u64)?
                    };
                    gas = gas.checked_add(step_gas)?;
                    if gas > gas_budget {
                        return None;
                    }
                }
                RegOp::LoadConstInt { dst, value } => regs[dst as usize] = RegVal::Int(value),
                RegOp::LoadConstBool { dst, value } => regs[dst as usize] = RegVal::Bool(value),
                RegOp::Move { dst, src } => regs[dst as usize] = regs[src as usize],
                RegOp::LoadLocal { dst, slot } => {
                    regs[dst as usize] = *locals.get(slot as usize)?
                }
                RegOp::StoreLocal { slot, src } => {
                    *locals.get_mut(slot as usize)? = regs[src as usize];
                }
                RegOp::LoadArg { dst, slot } => regs[dst as usize] = args[slot as usize],
                RegOp::StoreArg { slot, src } => args[slot as usize] = regs[src as usize],
                RegOp::Add { dst, a, b } => {
                    let v = regs[a as usize]
                        .as_int()?
                        .checked_add(regs[b as usize].as_int()?)?;
                    regs[dst as usize] = RegVal::Int(v);
                }
                RegOp::Sub { dst, a, b } => {
                    let v = regs[a as usize]
                        .as_int()?
                        .checked_sub(regs[b as usize].as_int()?)?;
                    regs[dst as usize] = RegVal::Int(v);
                }
                RegOp::Mul { dst, a, b } => {
                    let v = regs[a as usize]
                        .as_int()?
                        .checked_mul(regs[b as usize].as_int()?)?;
                    regs[dst as usize] = RegVal::Int(v);
                }
                RegOp::Div { dst, a, b } => {
                    let rhs = regs[b as usize].as_int()?;
                    if rhs == 0 {
                        return None;
                    }
                    let v = regs[a as usize].as_int()?.checked_div(rhs)?;
                    regs[dst as usize] = RegVal::Int(v);
                }
                RegOp::Mod { dst, a, b } => {
                    let rhs = regs[b as usize].as_int()?;
                    if rhs == 0 {
                        return None;
                    }
                    let v = regs[a as usize].as_int()?.checked_rem(rhs)?;
                    regs[dst as usize] = RegVal::Int(v);
                }
                RegOp::Neg { dst, src } => {
                    regs[dst as usize] = RegVal::Int(regs[src as usize].as_int()?.checked_neg()?);
                }
                RegOp::Abs { dst, src } => {
                    regs[dst as usize] = RegVal::Int(regs[src as usize].as_int()?.checked_abs()?);
                }
                RegOp::Inc { dst, src } => {
                    regs[dst as usize] = RegVal::Int(regs[src as usize].as_int()?.checked_add(1)?);
                }
                RegOp::Dec { dst, src } => {
                    regs[dst as usize] = RegVal::Int(regs[src as usize].as_int()?.checked_sub(1)?);
                }
                RegOp::BoolNot { dst, src } => {
                    regs[dst as usize] = RegVal::Bool(!regs[src as usize].as_bool());
                }
                RegOp::BoolAnd { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Bool(regs[a as usize].as_bool() && regs[b as usize].as_bool());
                }
                RegOp::BoolOr { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Bool(regs[a as usize].as_bool() || regs[b as usize].as_bool());
                }
                RegOp::Nz { dst, src } => {
                    regs[dst as usize] = RegVal::Bool(regs[src as usize].as_int()? != 0);
                }
                RegOp::BitAnd { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Int(regs[a as usize].as_int()? & regs[b as usize].as_int()?);
                }
                RegOp::BitOr { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Int(regs[a as usize].as_int()? | regs[b as usize].as_int()?);
                }
                RegOp::BitXor { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Int(regs[a as usize].as_int()? ^ regs[b as usize].as_int()?);
                }
                RegOp::Invert { dst, src } => {
                    regs[dst as usize] = RegVal::Int(!regs[src as usize].as_int()?);
                }
                RegOp::Sign { dst, src } => {
                    regs[dst as usize] = RegVal::Int(regs[src as usize].as_int()?.signum());
                }
                RegOp::Min { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Int(regs[a as usize].as_int()?.min(regs[b as usize].as_int()?));
                }
                RegOp::Max { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Int(regs[a as usize].as_int()?.max(regs[b as usize].as_int()?));
                }
                RegOp::Within { dst, x, a, b } => {
                    let xv = regs[x as usize].as_int()?;
                    let av = regs[a as usize].as_int()?;
                    let bv = regs[b as usize].as_int()?;
                    regs[dst as usize] = RegVal::Bool(av <= xv && xv < bv);
                }
                RegOp::Equal { dst, a, b } => {
                    regs[dst as usize] = RegVal::Bool(regs[a as usize] == regs[b as usize]);
                }
                RegOp::NotEqual { dst, a, b } => {
                    regs[dst as usize] = RegVal::Bool(regs[a as usize] != regs[b as usize]);
                }
                RegOp::NumEqual { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Bool(regs[a as usize].as_int()? == regs[b as usize].as_int()?);
                }
                RegOp::NumNotEqual { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Bool(regs[a as usize].as_int()? != regs[b as usize].as_int()?);
                }
                RegOp::Lt { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Bool(regs[a as usize].as_int()? < regs[b as usize].as_int()?);
                }
                RegOp::Le { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Bool(regs[a as usize].as_int()? <= regs[b as usize].as_int()?);
                }
                RegOp::Gt { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Bool(regs[a as usize].as_int()? > regs[b as usize].as_int()?);
                }
                RegOp::Ge { dst, a, b } => {
                    regs[dst as usize] =
                        RegVal::Bool(regs[a as usize].as_int()? >= regs[b as usize].as_int()?);
                }
                RegOp::Jump { target } => pc = target as usize,
                RegOp::JumpIf { cond, target } => {
                    if regs[cond as usize].as_bool() {
                        pc = target as usize;
                    }
                }
                RegOp::JumpIfNot { cond, target } => {
                    if !regs[cond as usize].as_bool() {
                        pc = target as usize;
                    }
                }
                RegOp::Ret => break,
            }
        }

        let stack = self.live_stack.iter().map(|&r| regs[r as usize]).collect();
        Some((
            RegisterIrResult {
                stack,
                neovm_instruction_count: steps,
            },
            gas,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutionEngine, VmState as VMState};
    use num_traits::ToPrimitive;

    fn assert_ir_matches_neovm(bytes: Vec<u8>) {
        let script = Script::new(bytes, false).expect("script");
        let ir = RegisterIrProgram::lower(&script).expect("must lower");
        let res = ir.execute(&mut [], &mut []).expect("must execute");

        let mut engine = ExecutionEngine::new(None);
        engine.load_script(script, -1, 0).expect("load");
        assert_eq!(engine.execute(), VMState::HALT);
        assert_eq!(res.neovm_instruction_count, engine.instructions_executed);
        let vm_stack = engine.result_stack();
        assert_eq!(vm_stack.len(), res.stack.len());
        for (idx, reg_val) in res.stack.iter().enumerate() {
            let item = vm_stack.peek(res.stack.len() - 1 - idx).expect("peek");
            match *reg_val {
                RegVal::Int(expected) => {
                    let actual = item.as_int().expect("int").to_i128().expect("i128");
                    assert_eq!(actual, expected);
                }
                RegVal::Bool(expected) => {
                    assert_eq!(item.as_bool().expect("bool"), expected);
                }
            }
        }
    }

    #[test]
    fn register_ir_matches_canonical_neovm_on_arithmetic_and_comparisons() {
        let scripts: Vec<Vec<u8>> = vec![
            // (10 + 7) * 3 - 5 = 46
            vec![
                OpCode::PUSH10.byte(),
                OpCode::PUSH7.byte(),
                OpCode::ADD.byte(),
                OpCode::PUSH3.byte(),
                OpCode::MUL.byte(),
                OpCode::PUSH5.byte(),
                OpCode::SUB.byte(),
                OpCode::RET.byte(),
            ],
            // (-9).abs() / 2 = 4, 9 % 2 = 1, 4 > 1 = true
            vec![
                OpCode::PUSH9.byte(),
                OpCode::NEGATE.byte(),
                OpCode::ABS.byte(),
                OpCode::DUP.byte(),
                OpCode::PUSH2.byte(),
                OpCode::DIV.byte(),
                OpCode::SWAP.byte(),
                OpCode::PUSH2.byte(),
                OpCode::MOD.byte(),
                OpCode::GT.byte(),
                OpCode::RET.byte(),
            ],
            // Over / inc / dec / equal / not
            vec![
                OpCode::PUSH3.byte(),
                OpCode::PUSH4.byte(),
                OpCode::OVER.byte(),
                OpCode::INC.byte(),
                OpCode::EQUAL.byte(),
                OpCode::NOT.byte(),
                OpCode::RET.byte(),
            ],
            // Strict EQUAL vs coercive NUMEQUAL parity
            vec![
                OpCode::PUSHT.byte(),
                OpCode::PUSH1.byte(),
                OpCode::EQUAL.byte(),
                OpCode::PUSHF.byte(),
                OpCode::PUSH0.byte(),
                OpCode::NOTEQUAL.byte(),
                OpCode::PUSHT.byte(),
                OpCode::PUSH1.byte(),
                OpCode::NUMEQUAL.byte(),
                OpCode::PUSHF.byte(),
                OpCode::PUSH0.byte(),
                OpCode::NUMNOTEQUAL.byte(),
                OpCode::RET.byte(),
            ],
            // Bitwise, SIGN, MIN/MAX, WITHIN, NIP/TUCK/ROT, BOOLAND/BOOLOR/NZ
            vec![
                OpCode::PUSH5.byte(),
                OpCode::NEGATE.byte(),
                OpCode::INVERT.byte(),
                OpCode::PUSH3.byte(),
                OpCode::AND.byte(),
                OpCode::PUSH6.byte(),
                OpCode::OR.byte(),
                OpCode::PUSH2.byte(),
                OpCode::XOR.byte(),
                OpCode::SIGN.byte(),
                OpCode::PUSH7.byte(),
                OpCode::PUSH4.byte(),
                OpCode::MIN.byte(),
                OpCode::PUSH9.byte(),
                OpCode::MAX.byte(),
                OpCode::NIP.byte(),
                OpCode::PUSH5.byte(),
                OpCode::PUSH2.byte(),
                OpCode::PUSH8.byte(),
                OpCode::WITHIN.byte(),
                OpCode::PUSH0.byte(),
                OpCode::NZ.byte(),
                OpCode::BOOLOR.byte(),
                OpCode::PUSHT.byte(),
                OpCode::BOOLAND.byte(),
                OpCode::PUSH1.byte(),
                OpCode::PUSH2.byte(),
                OpCode::PUSH3.byte(),
                OpCode::ROT.byte(),
                OpCode::TUCK.byte(),
                OpCode::RET.byte(),
            ],
        ];

        for bytes in scripts {
            assert_ir_matches_neovm(bytes);
        }
    }

    #[test]
    fn register_ir_supports_branches_bounded_loops_and_step_budget() {
        // Forward if/else: PUSH10; PUSHT; JMPIFNOT +4; PUSH1; JMP +3; PUSH2; RET
        assert_ir_matches_neovm(vec![
            OpCode::PUSH10.byte(),
            OpCode::PUSHT.byte(),
            OpCode::JMPIFNOT.byte(),
            5, // ip=2 -> target=7 (PUSH2)
            OpCode::PUSH1.byte(),
            OpCode::JMP.byte(),
            3, // ip=5 -> target=8 (RET)
            OpCode::PUSH2.byte(),
            OpCode::RET.byte(),
        ]);

        // Countdown sum loop (1 + 2 + 3 + 4 + 5 = 15) using pure stack ops:
        //   0: PUSH0           (sum = 0)
        //   1: PUSH5           (n = 5)
        // loop (ip=2):
        //   2: DUP             (sum, n, n)
        //   3: JMPIFNOT +9     (ip=3 -> 12: DROP; RET)
        //   5: SWAP            (n, sum)
        //   6: OVER            (n, sum, n)
        //   7: ADD             (n, sum+n)
        //   8: SWAP            (sum+n, n)
        //   9: DEC             (sum+n, n-1)
        //  10: JMP -8          (ip=10 -> 2: loop)
        // done (ip=12):
        //  12: DROP            (sum)
        //  13: RET
        let loop_script = vec![
            OpCode::PUSH0.byte(),
            OpCode::PUSH5.byte(),
            OpCode::DUP.byte(),
            OpCode::JMPIFNOT.byte(),
            9,
            OpCode::SWAP.byte(),
            OpCode::OVER.byte(),
            OpCode::ADD.byte(),
            OpCode::SWAP.byte(),
            OpCode::DEC.byte(),
            OpCode::JMP.byte(),
            (-8i8) as u8,
            OpCode::DROP.byte(),
            OpCode::RET.byte(),
        ];
        let parsed = Script::new(loop_script.clone(), false).unwrap();
        let ir = RegisterIrProgram::lower(&parsed).expect("loop lowers");
        assert!(ir.has_branches);
        assert_ir_matches_neovm(loop_script);

        // Tight budget triggers safe fallback (`None`).
        assert!(ir.execute_with_budget(&mut [], &mut [], 10).is_none());

        // Unreachable-exit self-loop (`JMP 0`) is rejected at lowering time.
        let inf = Script::new(vec![OpCode::JMP.byte(), 0], false).unwrap();
        assert!(RegisterIrProgram::lower(&inf).is_none());

        // Conditional loop with reachable `RET` lowers and hits `step_budget`.
        //   0: PUSH1; 1: DUP; 2: JMPIF(-1 -> ip=1); 4: RET
        let spin = Script::new(
            vec![
                OpCode::PUSH1.byte(),
                OpCode::DUP.byte(),
                OpCode::JMPIF.byte(),
                (-1i8) as u8,
                OpCode::RET.byte(),
            ],
            false,
        )
        .unwrap();
        let spin_ir = RegisterIrProgram::lower(&spin).expect("conditional loop lowers");
        assert!(spin_ir.execute_with_budget(&mut [], &mut [], 25).is_none());
    }

    #[test]
    fn register_ir_rejects_div_by_zero_mismatch_and_unsupported_opcodes() {
        let div_zero = Script::new(
            vec![
                OpCode::PUSH5.byte(),
                OpCode::PUSH0.byte(),
                OpCode::DIV.byte(),
                OpCode::RET.byte(),
            ],
            false,
        )
        .unwrap();
        let ir = RegisterIrProgram::lower(&div_zero).expect("lowers");
        assert!(ir.execute(&mut [], &mut []).is_none());

        // Conflicting stack depth at merge point (then pushes 1, else pushes 0) must reject.
        let bad_merge = Script::new(
            vec![
                OpCode::PUSHT.byte(),
                OpCode::JMPIFNOT.byte(),
                3, // ip=1 -> ip=4 (RET, depth=0)
                OpCode::PUSH1.byte(),
                OpCode::RET.byte(), // depth=1 on fallthrough, depth=0 on jump
            ],
            false,
        )
        .unwrap();
        assert!(RegisterIrProgram::lower(&bad_merge).is_none());

        let with_syscall = Script::new(vec![OpCode::SYSCALL.byte(), 0, 0, 0, 0], false).unwrap();
        assert!(RegisterIrProgram::lower(&with_syscall).is_none());
    }
}
