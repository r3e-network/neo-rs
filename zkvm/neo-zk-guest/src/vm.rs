//! Pure `#![no_std]` + `alloc` deterministic NeoVM verifier for `zkNeo`.
//!
//! Executes supported pure-computation Neo N3 bytecode scripts (constants,
//! control flow, slots, stack ops, splice/buffers, bitwise, bounded 32-byte
//! `BigInt` arithmetic, arrays/structs) with exact pre-`HF_Huyao` opcode fee
//! accounting (`OPCODE_PRICE_TABLE[op] * exec_fee_factor * 1_000` femtoGAS,
//! matching `neo-execution::ApplicationEngine` bit-for-bit).
//!
//! Any unsupported opcode (e.g. `SYSCALL`, `CALLT`, `TRY`/`THROW`, `NEWMAP`)
//! fails closed with [`VmVerifyError::UnsupportedOpcode`] so unverified script
//! semantics can never silently pass inside a zkVM proof.

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::cmp::Ordering;
use neo_primitives::UInt256;
use num_bigint::{BigInt, Sign};
use num_traits::{Signed, ToPrimitive, Zero};

use crate::mpt::hash256;

/// Scaling factor between raw `OPCODE_PRICE_TABLE * exec_fee_factor` units and femtoGAS.
pub const OPCODE_PRICE_MULTIPLIER: u128 = 1_000;
/// Scaling factor between datoshi (1e-8 GAS) and femtoGAS (1e-15 GAS).
pub const FEMTO_PER_DATOSHI: u128 = 10_000_000;

/// Neo N3 VM `VmState::HALT`.
pub const VM_STATE_HALT: u8 = 1;
/// Neo N3 VM `VmState::FAULT`.
pub const VM_STATE_FAULT: u8 = 2;

/// Neo N3 VM consensus bounds.
pub const MAX_STACK_SIZE: usize = 2_048;
pub const MAX_INVOCATION_STACK_SIZE: usize = 1_024;
pub const MAX_ITEM_SIZE: usize = 65_536;
pub const MAX_INTEGER_SIZE: usize = 32;
pub const MAX_SHIFT: u32 = 256;
pub const MAX_SCRIPT_SIZE: usize = 512 * 1024;

/// Exact Neo N3 v3.10.1/v3.11.3 pre-`HF_Huyao` opcode price table (transcribed
/// verbatim from `neo-execution/src/application_engine/op_code_prices.rs`).
pub const OPCODE_PRICE_TABLE: [u64; 256] = [
    1, 1, 1, 1, 4, 4, 0, 0, 1, 1, 4, 1, 8, 512, 4096, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 512, 512, 512, 32768, 0, 1,
    512, 4, 4, 4, 4, 4, 0, 0, 0, 2, 0, 2, 2, 0, 16, 16, 2, 2, 0, 2, 2, 0, 2, 2, 16, 2, 2, 16, 16,
    64, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 256, 2048, 0, 2048, 2048, 2048, 2048, 0,
    4, 8, 8, 8, 0, 0, 0, 32, 32, 4, 4, 4, 4, 4, 8, 8, 8, 8, 8, 64, 64, 32, 2048, 0, 8, 8, 4, 8, 8,
    0, 0, 0, 0, 4, 0, 8, 8, 8, 8, 8, 8, 8, 8, 8, 0, 0, 2048, 2048, 2048, 2048, 16, 512, 512, 16,
    512, 0, 8, 0, 4, 64, 16, 8192, 64, 8192, 8192, 8192, 16, 16, 16, 0, 0, 0, 2, 2, 0, 8192, 0, 0,
    0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0,
];

/// Errors returned when a script cannot be verified inside the `zkNeo` guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmVerifyError {
    /// Opcode is outside the verified pure-VM subset.
    UnsupportedOpcode(u8),
    /// Script exceeded maximum allowed byte length.
    ScriptTooLarge,
}

/// Deterministic output of executing one script inside the `zkNeo` VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmExecutionResult {
    /// [`VM_STATE_HALT`] or [`VM_STATE_FAULT`].
    pub vm_state: u8,
    /// Exact consumed execution fee in femtoGAS (`1e-15 GAS`).
    pub gas_consumed_femto: u128,
    /// Canonical commitment over the resulting evaluation stack.
    pub result_stack_hash: UInt256,
}

#[derive(Debug, Clone)]
enum StackItem {
    Null,
    Boolean(bool),
    Integer(BigInt),
    ByteString(Vec<u8>),
    Buffer(Rc<RefCell<Vec<u8>>>),
    Array(Rc<RefCell<Vec<StackItem>>>),
    Struct(Rc<RefCell<Vec<StackItem>>>),
}

impl StackItem {
    fn type_byte(&self) -> u8 {
        match self {
            Self::Null => 0x00,
            Self::Boolean(_) => 0x20,
            Self::Integer(_) => 0x21,
            Self::ByteString(_) => 0x28,
            Self::Buffer(_) => 0x30,
            Self::Array(_) => 0x40,
            Self::Struct(_) => 0x41,
        }
    }

    fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    fn to_bool(&self) -> Result<bool, ()> {
        match self {
            Self::Null => Ok(false),
            Self::Boolean(b) => Ok(*b),
            Self::Integer(i) => Ok(!i.is_zero()),
            Self::ByteString(b) => {
                if b.len() > MAX_INTEGER_SIZE {
                    Err(())
                } else {
                    Ok(b.iter().any(|&x| x != 0))
                }
            }
            Self::Buffer(_) | Self::Array(_) | Self::Struct(_) => Ok(true),
        }
    }

    fn to_int(&self) -> Result<BigInt, ()> {
        match self {
            Self::Boolean(b) => Ok(if *b { BigInt::from(1) } else { BigInt::from(0) }),
            Self::Integer(i) => Ok(i.clone()),
            Self::ByteString(b) => bytes_to_bigint(b),
            Self::Buffer(buf) => bytes_to_bigint(&buf.borrow()),
            Self::Null | Self::Array(_) | Self::Struct(_) => Err(()),
        }
    }

    fn validate_message_text(&self) -> Result<(), ()> {
        match self {
            Self::Null => Ok(()),
            Self::Boolean(_) => Ok(()),
            Self::Integer(i) => {
                if i.is_zero() {
                    Ok(())
                } else {
                    let bytes = i.to_signed_bytes_le();
                    if bytes.len() > MAX_INTEGER_SIZE {
                        Err(())
                    } else {
                        core::str::from_utf8(&bytes).map(|_| ()).map_err(|_| ())
                    }
                }
            }
            Self::ByteString(b) => core::str::from_utf8(b).map(|_| ()).map_err(|_| ()),
            Self::Buffer(buf) => core::str::from_utf8(&buf.borrow())
                .map(|_| ())
                .map_err(|_| ()),
            Self::Array(_) | Self::Struct(_) => Err(()),
        }
    }

    fn to_bytes(&self) -> Result<Vec<u8>, ()> {
        match self {
            Self::Boolean(b) => Ok(vec![u8::from(*b)]),
            Self::Integer(i) => {
                if i.is_zero() {
                    Ok(Vec::new())
                } else {
                    let bytes = i.to_signed_bytes_le();
                    if bytes.len() > MAX_INTEGER_SIZE {
                        Err(())
                    } else {
                        Ok(bytes)
                    }
                }
            }
            Self::ByteString(b) => Ok(b.clone()),
            Self::Buffer(buf) => Ok(buf.borrow().clone()),
            Self::Null | Self::Array(_) | Self::Struct(_) => Err(()),
        }
    }

    fn deep_clone_struct(&self, depth: usize) -> Result<Self, ()> {
        if depth > 64 {
            return Err(());
        }
        match self {
            Self::Struct(items) => {
                let mut cloned = Vec::with_capacity(items.borrow().len());
                for item in items.borrow().iter() {
                    cloned.push(item.deep_clone_struct(depth + 1)?);
                }
                Ok(Self::Struct(Rc::new(RefCell::new(cloned))))
            }
            other => Ok(other.clone()),
        }
    }

    fn equals(&self, other: &Self, depth: usize) -> Result<bool, ()> {
        if depth > 64 {
            return Err(());
        }
        Ok(match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::Integer(a), Self::Integer(b)) => a == b,
            (Self::ByteString(a), Self::ByteString(b)) => a == b,
            (Self::Buffer(a), Self::Buffer(b)) => Rc::ptr_eq(a, b),
            (Self::Array(a), Self::Array(b)) => Rc::ptr_eq(a, b),
            (Self::Struct(a), Self::Struct(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok(true);
                }
                let ba = a.borrow();
                let bb = b.borrow();
                if ba.len() != bb.len() {
                    return Ok(false);
                }
                for (x, y) in ba.iter().zip(bb.iter()) {
                    if !x.equals(y, depth + 1)? {
                        return Ok(false);
                    }
                }
                true
            }
            // Official NeoVM `PrimitiveType.Equals` is strictly type-checked:
            // cross-type primitive pairs (e.g. Integer(1) vs Boolean(true) or
            // ByteString([1])) are never equal.
            _ => false,
        })
    }

    fn encode_for_commit(&self, out: &mut Vec<u8>, depth: usize) {
        if depth > 32 || out.len() > MAX_ITEM_SIZE {
            out.push(0xFF);
            return;
        }
        out.push(self.type_byte());
        match self {
            Self::Null => {}
            Self::Boolean(b) => out.push(u8::from(*b)),
            Self::Integer(i) => {
                let bytes = if i.is_zero() {
                    Vec::new()
                } else {
                    i.to_signed_bytes_le()
                };
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Self::ByteString(b) => {
                out.extend_from_slice(&(b.len() as u32).to_le_bytes());
                out.extend_from_slice(b);
            }
            Self::Buffer(buf) => {
                let b = buf.borrow();
                out.extend_from_slice(&(b.len() as u32).to_le_bytes());
                out.extend_from_slice(&b);
            }
            Self::Array(items) | Self::Struct(items) => {
                let list = items.borrow();
                out.extend_from_slice(&(list.len() as u32).to_le_bytes());
                for item in list.iter() {
                    item.encode_for_commit(out, depth + 1);
                }
            }
        }
    }
}

fn bytes_to_bigint(bytes: &[u8]) -> Result<BigInt, ()> {
    if bytes.is_empty() {
        return Ok(BigInt::from(0));
    }
    if bytes.len() > MAX_INTEGER_SIZE {
        return Err(());
    }
    Ok(BigInt::from_signed_bytes_le(bytes))
}

fn check_int_size(val: &BigInt) -> Result<(), ()> {
    if val.is_zero() {
        return Ok(());
    }
    let bytes = val.to_signed_bytes_le();
    if bytes.len() > MAX_INTEGER_SIZE {
        Err(())
    } else {
        Ok(())
    }
}

fn int_pow(base: &BigInt, exp: u32) -> Result<BigInt, ()> {
    if exp > MAX_SHIFT {
        return Err(());
    }
    let mut result = BigInt::from(1);
    let mut cur = base.clone();
    let mut e = exp;
    while e > 0 {
        if e & 1 == 1 {
            result *= &cur;
            check_int_size(&result)?;
        }
        e >>= 1;
        if e > 0 {
            cur = &cur * &cur;
            check_int_size(&cur)?;
        }
    }
    Ok(result)
}

fn int_sqrt(val: &BigInt) -> Result<BigInt, ()> {
    if val.is_negative() {
        return Err(());
    }
    Ok(val.sqrt())
}

fn commit_stack(stack: &[StackItem]) -> UInt256 {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&(stack.len() as u32).to_le_bytes());
    for item in stack {
        item.encode_for_commit(&mut buf, 0);
    }
    hash256(&buf)
}

struct Frame {
    ip: usize,
    locals: Option<Vec<StackItem>>,
    args: Option<Vec<StackItem>>,
}

struct Reader<'a> {
    script: &'a [u8],
}

impl<'a> Reader<'a> {
    fn slice(&self, start: usize, len: usize) -> Result<&'a [u8], ()> {
        let end = start.checked_add(len).ok_or(())?;
        if end > self.script.len() {
            return Err(());
        }
        Ok(&self.script[start..end])
    }

    fn u8(&self, pos: usize) -> Result<u8, ()> {
        self.script.get(pos).copied().ok_or(())
    }

    fn i8(&self, pos: usize) -> Result<i8, ()> {
        Ok(self.u8(pos)? as i8)
    }

    fn u16(&self, pos: usize) -> Result<u16, ()> {
        let b = self.slice(pos, 2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn i32(&self, pos: usize) -> Result<i32, ()> {
        let b = self.slice(pos, 4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u32(&self, pos: usize) -> Result<u32, ()> {
        let b = self.slice(pos, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

fn jump_target(ip: usize, offset: i32, script_len: usize) -> Result<usize, ()> {
    let target = (ip as i64).checked_add(i64::from(offset)).ok_or(())?;
    if target < 0 || target >= script_len as i64 {
        return Err(());
    }
    Ok(target as usize)
}

fn push(stack: &mut Vec<StackItem>, item: StackItem) -> Result<(), ()> {
    if stack.len() >= MAX_STACK_SIZE {
        return Err(());
    }
    stack.push(item);
    Ok(())
}

fn pop(stack: &mut Vec<StackItem>) -> Result<StackItem, ()> {
    stack.pop().ok_or(())
}

/// Executes a pure-computation Neo N3 script deterministically with exact
/// pre-`HF_Huyao` opcode gas accounting.
pub fn execute_script(
    script: &[u8],
    exec_fee_factor: u32,
    gas_limit_datoshi: u64,
) -> Result<VmExecutionResult, VmVerifyError> {
    if script.len() > MAX_SCRIPT_SIZE {
        return Err(VmVerifyError::ScriptTooLarge);
    }
    let reader = Reader { script };
    let gas_limit_femto = u128::from(gas_limit_datoshi).saturating_mul(FEMTO_PER_DATOSHI);
    let mut gas_consumed_femto = 0u128;
    let mut stack: Vec<StackItem> = Vec::with_capacity(16);
    let mut static_slots: Option<Vec<StackItem>> = None;
    let mut call_stack: Vec<Frame> = vec![Frame {
        ip: 0,
        locals: None,
        args: None,
    }];

    macro_rules! fault {
        () => {
            return Ok(VmExecutionResult {
                vm_state: VM_STATE_FAULT,
                gas_consumed_femto,
                result_stack_hash: hash256(&[]),
            })
        };
    }

    macro_rules! try_vm {
        ($expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(()) => fault!(),
            }
        };
    }

    loop {
        let call_depth = call_stack.len();
        let Some(frame) = call_stack.last_mut() else {
            return Ok(VmExecutionResult {
                vm_state: VM_STATE_HALT,
                gas_consumed_femto,
                result_stack_hash: commit_stack(&stack),
            });
        };
        if frame.ip >= script.len() {
            // Implicit RET at end of script (price 0).
            call_stack.pop();
            continue;
        }
        let op_ip = frame.ip;
        let op = script[op_ip];

        // Exact pre-Huyao opcode fee charged before executing the instruction.
        let step_femto = u128::from(OPCODE_PRICE_TABLE[usize::from(op)])
            .saturating_mul(u128::from(exec_fee_factor))
            .saturating_mul(OPCODE_PRICE_MULTIPLIER);
        gas_consumed_femto = gas_consumed_femto.saturating_add(step_femto);
        if gas_consumed_femto > gas_limit_femto {
            fault!();
        }

        let mut next_ip = op_ip + 1;

        match op {
            // --- Constants ---
            0x00 => {
                // PUSHINT8
                let b = try_vm!(reader.slice(next_ip, 1));
                next_ip += 1;
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from_signed_bytes_le(b))));
            }
            0x01 => {
                // PUSHINT16
                let b = try_vm!(reader.slice(next_ip, 2));
                next_ip += 2;
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from_signed_bytes_le(b))));
            }
            0x02 => {
                // PUSHINT32
                let b = try_vm!(reader.slice(next_ip, 4));
                next_ip += 4;
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from_signed_bytes_le(b))));
            }
            0x03 => {
                // PUSHINT64
                let b = try_vm!(reader.slice(next_ip, 8));
                next_ip += 8;
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from_signed_bytes_le(b))));
            }
            0x04 => {
                // PUSHINT128
                let b = try_vm!(reader.slice(next_ip, 16));
                next_ip += 16;
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from_signed_bytes_le(b))));
            }
            0x05 => {
                // PUSHINT256
                let b = try_vm!(reader.slice(next_ip, 32));
                next_ip += 32;
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from_signed_bytes_le(b))));
            }
            0x08 => try_vm!(push(&mut stack, StackItem::Boolean(true))),  // PUSHT
            0x09 => try_vm!(push(&mut stack, StackItem::Boolean(false))), // PUSHF
            0x0B => try_vm!(push(&mut stack, StackItem::Null)),           // PUSHNULL
            0x0C => {
                // PUSHDATA1
                let len = usize::from(try_vm!(reader.u8(next_ip)));
                next_ip += 1;
                if len > MAX_ITEM_SIZE {
                    fault!();
                }
                let data = try_vm!(reader.slice(next_ip, len));
                next_ip += len;
                try_vm!(push(&mut stack, StackItem::ByteString(data.to_vec())));
            }
            0x0D => {
                // PUSHDATA2
                let len = usize::from(try_vm!(reader.u16(next_ip)));
                next_ip += 2;
                if len > MAX_ITEM_SIZE {
                    fault!();
                }
                let data = try_vm!(reader.slice(next_ip, len));
                next_ip += len;
                try_vm!(push(&mut stack, StackItem::ByteString(data.to_vec())));
            }
            0x0E => {
                // PUSHDATA4
                let len = try_vm!(reader.u32(next_ip)) as usize;
                next_ip += 4;
                if len > MAX_ITEM_SIZE {
                    fault!();
                }
                let data = try_vm!(reader.slice(next_ip, len));
                next_ip += len;
                try_vm!(push(&mut stack, StackItem::ByteString(data.to_vec())));
            }
            0x0F => try_vm!(push(&mut stack, StackItem::Integer(BigInt::from(-1)))), // PUSHM1
            0x10..=0x20 => {
                // PUSH0..=PUSH16
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from(i64::from(op - 0x10)))));
            }

            // --- Control flow ---
            0x21 => {} // NOP
            0x22 => {
                // JMP
                let off = i32::from(try_vm!(reader.i8(next_ip)));
                next_ip = try_vm!(jump_target(op_ip, off, script.len()));
            }
            0x23 => {
                // JMP_L
                let off = try_vm!(reader.i32(next_ip));
                next_ip = try_vm!(jump_target(op_ip, off, script.len()));
            }
            0x24..=0x27 => {
                // JMPIF / JMPIF_L / JMPIFNOT / JMPIFNOT_L
                let is_long = op == 0x25 || op == 0x27;
                let invert = op == 0x26 || op == 0x27;
                let off = if is_long {
                    let v = try_vm!(reader.i32(next_ip));
                    next_ip += 4;
                    v
                } else {
                    let v = i32::from(try_vm!(reader.i8(next_ip)));
                    next_ip += 1;
                    v
                };
                let cond = try_vm!(try_vm!(pop(&mut stack)).to_bool());
                if cond ^ invert {
                    next_ip = try_vm!(jump_target(op_ip, off, script.len()));
                }
            }
            0x28..=0x33 => {
                // JMPEQ..=JMPLE (+ _L variants)
                let is_long = (op - 0x28) % 2 == 1;
                let kind = (op - 0x28) / 2;
                let off = if is_long {
                    let v = try_vm!(reader.i32(next_ip));
                    next_ip += 4;
                    v
                } else {
                    let v = i32::from(try_vm!(reader.i8(next_ip)));
                    next_ip += 1;
                    v
                };
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let cmp = x1.cmp(&x2);
                let take = match kind {
                    0 => cmp == Ordering::Equal,
                    1 => cmp != Ordering::Equal,
                    2 => cmp == Ordering::Greater,
                    3 => cmp != Ordering::Less,
                    4 => cmp == Ordering::Less,
                    _ => cmp != Ordering::Greater,
                };
                if take {
                    next_ip = try_vm!(jump_target(op_ip, off, script.len()));
                }
            }
            0x34 | 0x35 => {
                // CALL / CALL_L
                if call_depth >= MAX_INVOCATION_STACK_SIZE {
                    fault!();
                }
                let (off, ret_ip) = if op == 0x34 {
                    (i32::from(try_vm!(reader.i8(next_ip))), next_ip + 1)
                } else {
                    (try_vm!(reader.i32(next_ip)), next_ip + 4)
                };
                let target = try_vm!(jump_target(op_ip, off, script.len()));
                frame.ip = ret_ip;
                call_stack.push(Frame {
                    ip: target,
                    locals: None,
                    args: None,
                });
                continue;
            }
            0x38 => fault!(), // ABORT
            0x39 => {
                // ASSERT
                if !try_vm!(try_vm!(pop(&mut stack)).to_bool()) {
                    fault!();
                }
            }
            0xE0 => {
                // ABORTMSG
                let _ = try_vm!(pop(&mut stack));
                fault!();
            }
            0xE1 => {
                // ASSERTMSG: validate message text (strict UTF-8 on primitive/buffer
                // or Null) unconditionally before evaluating the boolean condition,
                // matching NeoVM v3.11.5 `JumpTable.AssertMsg`.
                let msg = try_vm!(pop(&mut stack));
                try_vm!(msg.validate_message_text());
                if !try_vm!(try_vm!(pop(&mut stack)).to_bool()) {
                    fault!();
                }
            }
            0x40 => {
                // RET
                call_stack.pop();
                continue;
            }

            // --- Slots ---
            0x56 => {
                // INITSSLOT
                let count = usize::from(try_vm!(reader.u8(next_ip)));
                next_ip += 1;
                if count == 0 || static_slots.is_some() {
                    fault!();
                }
                static_slots = Some(vec![StackItem::Null; count]);
            }
            0x57 => {
                // INITSLOT
                let local_count = usize::from(try_vm!(reader.u8(next_ip)));
                let arg_count = usize::from(try_vm!(reader.u8(next_ip + 1)));
                next_ip += 2;
                if (local_count == 0 && arg_count == 0)
                    || frame.locals.is_some()
                    || frame.args.is_some()
                {
                    fault!();
                }
                if local_count > 0 {
                    frame.locals = Some(vec![StackItem::Null; local_count]);
                }
                if arg_count > 0 {
                    let mut args = Vec::with_capacity(arg_count);
                    for _ in 0..arg_count {
                        args.push(try_vm!(pop(&mut stack)));
                    }
                    frame.args = Some(args);
                }
            }
            0x58..=0x5F => {
                // LDSFLD0..=6 / LDSFLD
                let idx = if op == 0x5F {
                    let i = usize::from(try_vm!(reader.u8(next_ip)));
                    next_ip += 1;
                    i
                } else {
                    usize::from(op - 0x58)
                };
                let item = match static_slots.as_ref().and_then(|s| s.get(idx)) {
                    Some(v) => v.clone(),
                    None => fault!(),
                };
                try_vm!(push(&mut stack, item));
            }
            0x60..=0x67 => {
                // STSFLD0..=6 / STSFLD
                let idx = if op == 0x67 {
                    let i = usize::from(try_vm!(reader.u8(next_ip)));
                    next_ip += 1;
                    i
                } else {
                    usize::from(op - 0x60)
                };
                let val = try_vm!(pop(&mut stack));
                let Some(slot) = static_slots.as_mut().and_then(|s| s.get_mut(idx)) else {
                    fault!();
                };
                *slot = val;
            }
            0x68..=0x6F => {
                // LDLOC0..=6 / LDLOC
                let idx = if op == 0x6F {
                    let i = usize::from(try_vm!(reader.u8(next_ip)));
                    next_ip += 1;
                    i
                } else {
                    usize::from(op - 0x68)
                };
                let item = match frame.locals.as_ref().and_then(|s| s.get(idx)) {
                    Some(v) => v.clone(),
                    None => fault!(),
                };
                try_vm!(push(&mut stack, item));
            }
            0x70..=0x77 => {
                // STLOC0..=6 / STLOC
                let idx = if op == 0x77 {
                    let i = usize::from(try_vm!(reader.u8(next_ip)));
                    next_ip += 1;
                    i
                } else {
                    usize::from(op - 0x70)
                };
                let val = try_vm!(pop(&mut stack));
                let Some(slot) = frame.locals.as_mut().and_then(|s| s.get_mut(idx)) else {
                    fault!();
                };
                *slot = val;
            }
            0x78..=0x7F => {
                // LDARG0..=6 / LDARG
                let idx = if op == 0x7F {
                    let i = usize::from(try_vm!(reader.u8(next_ip)));
                    next_ip += 1;
                    i
                } else {
                    usize::from(op - 0x78)
                };
                let item = match frame.args.as_ref().and_then(|s| s.get(idx)) {
                    Some(v) => v.clone(),
                    None => fault!(),
                };
                try_vm!(push(&mut stack, item));
            }
            0x80..=0x87 => {
                // STARG0..=6 / STARG
                let idx = if op == 0x87 {
                    let i = usize::from(try_vm!(reader.u8(next_ip)));
                    next_ip += 1;
                    i
                } else {
                    usize::from(op - 0x80)
                };
                let val = try_vm!(pop(&mut stack));
                let Some(slot) = frame.args.as_mut().and_then(|s| s.get_mut(idx)) else {
                    fault!();
                };
                *slot = val;
            }

            // --- Stack ---
            0x43 => {
                // DEPTH
                let depth = stack.len() as u64;
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from(depth))));
            }
            0x45 => {
                // DROP
                let _ = try_vm!(pop(&mut stack));
            }
            0x46 => {
                // NIP
                if stack.len() < 2 {
                    fault!();
                }
                stack.remove(stack.len() - 2);
            }
            0x48 => {
                // XDROP
                let n = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(n) = n.to_usize() else { fault!() };
                if n >= stack.len() {
                    fault!();
                }
                let idx = stack.len() - 1 - n;
                stack.remove(idx);
            }
            0x49 => stack.clear(), // CLEAR
            0x4A => {
                // DUP
                let Some(top) = stack.last().cloned() else { fault!() };
                try_vm!(push(&mut stack, top));
            }
            0x4B => {
                // OVER
                if stack.len() < 2 {
                    fault!();
                }
                let item = stack[stack.len() - 2].clone();
                try_vm!(push(&mut stack, item));
            }
            0x4D => {
                // PICK
                let n = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(n) = n.to_usize() else { fault!() };
                if n >= stack.len() {
                    fault!();
                }
                let item = stack[stack.len() - 1 - n].clone();
                try_vm!(push(&mut stack, item));
            }
            0x4E => {
                // TUCK
                if stack.len() < 2 {
                    fault!();
                }
                let top = stack.last().cloned().unwrap();
                let pos = stack.len() - 2;
                if stack.len() >= MAX_STACK_SIZE {
                    fault!();
                }
                stack.insert(pos, top);
            }
            0x50 => {
                // SWAP
                let len = stack.len();
                if len < 2 {
                    fault!();
                }
                stack.swap(len - 1, len - 2);
            }
            0x51 => {
                // ROT
                let len = stack.len();
                if len < 3 {
                    fault!();
                }
                let item = stack.remove(len - 3);
                stack.push(item);
            }
            0x52 => {
                // ROLL
                let n = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(n) = n.to_usize() else { fault!() };
                if n >= stack.len() {
                    fault!();
                }
                if n > 0 {
                    let idx = stack.len() - 1 - n;
                    let item = stack.remove(idx);
                    stack.push(item);
                }
            }
            0x53 => {
                // REVERSE3
                let len = stack.len();
                if len < 3 {
                    fault!();
                }
                stack[len - 3..].reverse();
            }
            0x54 => {
                // REVERSE4
                let len = stack.len();
                if len < 4 {
                    fault!();
                }
                stack[len - 4..].reverse();
            }
            0x55 => {
                // REVERSEN
                let n = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(n) = n.to_usize() else { fault!() };
                if n > stack.len() {
                    fault!();
                }
                if n > 1 {
                    let start = stack.len() - n;
                    stack[start..].reverse();
                }
            }

            // --- Splice / Buffer ---
            0x88 => {
                // NEWBUFFER
                let n = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(len) = n.to_usize() else { fault!() };
                if len > MAX_ITEM_SIZE {
                    fault!();
                }
                try_vm!(push(&mut stack, StackItem::Buffer(Rc::new(RefCell::new(vec![0u8; len])))));
            }
            0x89 => {
                // MEMCPY
                let count = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let si = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let src = try_vm!(pop(&mut stack));
                let di = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let dst = try_vm!(pop(&mut stack));
                let (Some(count), Some(si), Some(di)) =
                    (count.to_usize(), si.to_usize(), di.to_usize())
                else {
                    fault!();
                };
                let StackItem::Buffer(dst_buf) = dst else { fault!() };
                let src_bytes = try_vm!(src.to_bytes());
                let Some(src_end) = si.checked_add(count) else { fault!() };
                let Some(dst_end) = di.checked_add(count) else { fault!() };
                let mut dst_mut = dst_buf.borrow_mut();
                if src_end > src_bytes.len() || dst_end > dst_mut.len() {
                    fault!();
                }
                dst_mut[di..dst_end].copy_from_slice(&src_bytes[si..src_end]);
            }
            0x8B => {
                // CAT
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_bytes());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_bytes());
                let total = match x1.len().checked_add(x2.len()) {
                    Some(n) if n <= MAX_ITEM_SIZE => n,
                    _ => fault!(),
                };
                let mut out = Vec::with_capacity(total);
                out.extend_from_slice(&x1);
                out.extend_from_slice(&x2);
                try_vm!(push(&mut stack, StackItem::Buffer(Rc::new(RefCell::new(out)))));
            }
            0x8C => {
                // SUBSTR
                let count = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let index = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x = try_vm!(try_vm!(pop(&mut stack)).to_bytes());
                let (Some(count), Some(index)) = (count.to_usize(), index.to_usize()) else {
                    fault!();
                };
                let Some(end) = index.checked_add(count) else { fault!() };
                if end > x.len() {
                    fault!();
                }
                try_vm!(push(
                    &mut stack,
                    StackItem::Buffer(Rc::new(RefCell::new(x[index..end].to_vec()))),
                ));
            }
            0x8D => {
                // LEFT
                let count = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x = try_vm!(try_vm!(pop(&mut stack)).to_bytes());
                let Some(count) = count.to_usize() else { fault!() };
                if count > x.len() {
                    fault!();
                }
                try_vm!(push(
                    &mut stack,
                    StackItem::Buffer(Rc::new(RefCell::new(x[..count].to_vec()))),
                ));
            }
            0x8E => {
                // RIGHT
                let count = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x = try_vm!(try_vm!(pop(&mut stack)).to_bytes());
                let Some(count) = count.to_usize() else { fault!() };
                if count > x.len() {
                    fault!();
                }
                let start = x.len() - count;
                try_vm!(push(
                    &mut stack,
                    StackItem::Buffer(Rc::new(RefCell::new(x[start..].to_vec()))),
                ));
            }

            // --- Bitwise / Equality ---
            0x90 => {
                // INVERT
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Integer(!x)));
            }
            0x91 => {
                // AND
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Integer(x1 & x2)));
            }
            0x92 => {
                // OR
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Integer(x1 | x2)));
            }
            0x93 => {
                // XOR
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Integer(x1 ^ x2)));
            }
            0x97 => {
                // EQUAL
                let x2 = try_vm!(pop(&mut stack));
                let x1 = try_vm!(pop(&mut stack));
                let eq = try_vm!(x1.equals(&x2, 0));
                try_vm!(push(&mut stack, StackItem::Boolean(eq)));
            }
            0x98 => {
                // NOTEQUAL
                let x2 = try_vm!(pop(&mut stack));
                let x1 = try_vm!(pop(&mut stack));
                let eq = try_vm!(x1.equals(&x2, 0));
                try_vm!(push(&mut stack, StackItem::Boolean(!eq)));
            }

            // --- Numeric ---
            0x99 => {
                // SIGN
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let s = match x.sign() {
                    Sign::Minus => -1i64,
                    Sign::NoSign => 0,
                    Sign::Plus => 1,
                };
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from(s))));
            }
            0x9A => {
                // ABS
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let res = x.abs();
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0x9B => {
                // NEGATE
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let res = -x;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0x9C => {
                // INC
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let res = x + 1;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0x9D => {
                // DEC
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let res = x - 1;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0x9E => {
                // ADD
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let res = x1 + x2;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0x9F => {
                // SUB
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let res = x1 - x2;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xA0 => {
                // MUL
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let res = x1 * x2;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xA1 => {
                // DIV
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                if x2.is_zero() {
                    fault!();
                }
                let res = x1 / x2;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xA2 => {
                // MOD
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                if x2.is_zero() {
                    fault!();
                }
                let res = x1 % x2;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xA3 => {
                // POW
                let exp = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let base = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(exp_u32) = exp.to_u32() else { fault!() };
                let res = try_vm!(int_pow(&base, exp_u32));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xA4 => {
                // SQRT
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let res = try_vm!(int_sqrt(&x));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xA5 => {
                // MODMUL
                let modulus = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                if modulus.is_zero() {
                    fault!();
                }
                let res = (x1 * x2) % modulus;
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xA6 => {
                // MODPOW (matches NeoVM / C# BigInteger.ModPow truncated remainder semantics,
                // including negative bases and negative moduli without panicking).
                let modulus = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let exp = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let base = try_vm!(try_vm!(pop(&mut stack)).to_int());
                if modulus.is_zero() {
                    fault!();
                }
                let res = if exp == BigInt::from(-1) {
                    // Modular inverse only defined when gcd == 1.
                    return Err(VmVerifyError::UnsupportedOpcode(op));
                } else if exp.is_negative() {
                    fault!();
                } else {
                    let mut result = BigInt::from(1) % &modulus;
                    let mut b = base % &modulus;
                    let mut e = exp;
                    while !e.is_zero() {
                        if e.bit(0) {
                            result = (result * &b) % &modulus;
                        }
                        e >>= 1usize;
                        if !e.is_zero() {
                            b = (&b * &b) % &modulus;
                        }
                    }
                    result
                };
                try_vm!(check_int_size(&res));
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xA8 => {
                // SHL
                let shift = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(s) = shift.to_u32() else { fault!() };
                if s > MAX_SHIFT {
                    fault!();
                }
                if s > 0 {
                    let res = x << s;
                    try_vm!(check_int_size(&res));
                    try_vm!(push(&mut stack, StackItem::Integer(res)));
                } else {
                    try_vm!(push(&mut stack, StackItem::Integer(x)));
                }
            }
            0xA9 => {
                // SHR
                let shift = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(s) = shift.to_u32() else { fault!() };
                if s > MAX_SHIFT {
                    fault!();
                }
                let res = if s > 0 { x >> s } else { x };
                try_vm!(push(&mut stack, StackItem::Integer(res)));
            }
            0xAA => {
                // NOT
                let b = try_vm!(try_vm!(pop(&mut stack)).to_bool());
                try_vm!(push(&mut stack, StackItem::Boolean(!b)));
            }
            0xAB => {
                // BOOLAND
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_bool());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_bool());
                try_vm!(push(&mut stack, StackItem::Boolean(x1 && x2)));
            }
            0xAC => {
                // BOOLOR
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_bool());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_bool());
                try_vm!(push(&mut stack, StackItem::Boolean(x1 || x2)));
            }
            0xB1 => {
                // NZ
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Boolean(!x.is_zero())));
            }
            0xB3 => {
                // NUMEQUAL
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Boolean(x1 == x2)));
            }
            0xB4 => {
                // NUMNOTEQUAL
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Boolean(x1 != x2)));
            }
            0xB5 => {
                // LT
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Boolean(x1 < x2)));
            }
            0xB6 => {
                // LE
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Boolean(x1 <= x2)));
            }
            0xB7 => {
                // GT
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Boolean(x1 > x2)));
            }
            0xB8 => {
                // GE
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Boolean(x1 >= x2)));
            }
            0xB9 => {
                // MIN
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Integer(x1.min(x2))));
            }
            0xBA => {
                // MAX
                let x2 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x1 = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Integer(x1.max(x2))));
            }
            0xBB => {
                // WITHIN
                let b = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let a = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let x = try_vm!(try_vm!(pop(&mut stack)).to_int());
                try_vm!(push(&mut stack, StackItem::Boolean(a <= x && x < b)));
            }

            // --- Compound ---
            0xC0 => {
                // PACK
                let size = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(size) = size.to_usize() else { fault!() };
                if size > stack.len() {
                    fault!();
                }
                let mut items = Vec::with_capacity(size);
                for _ in 0..size {
                    items.push(try_vm!(pop(&mut stack)));
                }
                try_vm!(push(&mut stack, StackItem::Array(Rc::new(RefCell::new(items)))));
            }
            0xC1 => {
                // UNPACK
                let item = try_vm!(pop(&mut stack));
                let list = match item {
                    StackItem::Array(a) | StackItem::Struct(a) => a.borrow().clone(),
                    _ => fault!(),
                };
                let count = list.len();
                for elem in list.into_iter().rev() {
                    try_vm!(push(&mut stack, elem));
                }
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from(count as u64))));
            }
            0xC2 => {
                // NEWARRAY0
                try_vm!(push(&mut stack, StackItem::Array(Rc::new(RefCell::new(Vec::new())))));
            }
            0xC3 => {
                // NEWARRAY
                let n = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(len) = n.to_usize() else { fault!() };
                if len > MAX_STACK_SIZE {
                    fault!();
                }
                try_vm!(push(
                    &mut stack,
                    StackItem::Array(Rc::new(RefCell::new(vec![StackItem::Null; len]))),
                ));
            }
            0xC5 => {
                // NEWSTRUCT0
                try_vm!(push(&mut stack, StackItem::Struct(Rc::new(RefCell::new(Vec::new())))));
            }
            0xC6 => {
                // NEWSTRUCT
                let n = try_vm!(try_vm!(pop(&mut stack)).to_int());
                let Some(len) = n.to_usize() else { fault!() };
                if len > MAX_STACK_SIZE {
                    fault!();
                }
                try_vm!(push(
                    &mut stack,
                    StackItem::Struct(Rc::new(RefCell::new(vec![StackItem::Null; len]))),
                ));
            }
            0xCA => {
                // SIZE
                let x = try_vm!(pop(&mut stack));
                let len = match x {
                    StackItem::ByteString(b) => b.len(),
                    StackItem::Buffer(b) => b.borrow().len(),
                    StackItem::Boolean(_) => 1,
                    StackItem::Integer(i) => {
                        if i.is_zero() {
                            0
                        } else {
                            let bytes = i.to_signed_bytes_le();
                            if bytes.len() > MAX_INTEGER_SIZE {
                                fault!();
                            }
                            bytes.len()
                        }
                    }
                    StackItem::Array(a) | StackItem::Struct(a) => a.borrow().len(),
                    _ => fault!(),
                };
                try_vm!(push(&mut stack, StackItem::Integer(BigInt::from(len as u64))));
            }
            0xCE => {
                // PICKITEM
                let key = try_vm!(pop(&mut stack));
                let collection = try_vm!(pop(&mut stack));
                let idx = try_vm!(key.to_int());
                let Some(idx) = idx.to_usize() else { fault!() };
                let picked = match collection {
                    StackItem::Array(a) | StackItem::Struct(a) => {
                        match a.borrow().get(idx).cloned() {
                            Some(v) => v,
                            None => fault!(),
                        }
                    }
                    StackItem::ByteString(b) => match b.get(idx).copied() {
                        Some(v) => StackItem::Integer(BigInt::from(v)),
                        None => fault!(),
                    },
                    StackItem::Buffer(b) => match b.borrow().get(idx).copied() {
                        Some(v) => StackItem::Integer(BigInt::from(v)),
                        None => fault!(),
                    },
                    StackItem::Boolean(b) => {
                        if idx == 0 {
                            StackItem::Integer(BigInt::from(u8::from(b)))
                        } else {
                            fault!()
                        }
                    }
                    StackItem::Integer(i) => {
                        let bytes = if i.is_zero() {
                            Vec::new()
                        } else {
                            let b = i.to_signed_bytes_le();
                            if b.len() > MAX_INTEGER_SIZE {
                                fault!();
                            }
                            b
                        };
                        match bytes.get(idx).copied() {
                            Some(v) => StackItem::Integer(BigInt::from(v)),
                            None => fault!(),
                        }
                    }
                    _ => fault!(),
                };
                try_vm!(push(&mut stack, picked));
            }
            0xCF => {
                // APPEND
                let item = try_vm!(pop(&mut stack));
                let item = try_vm!(item.deep_clone_struct(0));
                let target = try_vm!(pop(&mut stack));
                match target {
                    StackItem::Array(a) | StackItem::Struct(a) => {
                        let mut list = a.borrow_mut();
                        if list.len() >= MAX_STACK_SIZE {
                            fault!();
                        }
                        list.push(item);
                    }
                    _ => fault!(),
                }
            }
            0xD0 => {
                // SETITEM
                let val = try_vm!(pop(&mut stack));
                let val = try_vm!(val.deep_clone_struct(0));
                let key = try_vm!(pop(&mut stack));
                let target = try_vm!(pop(&mut stack));
                let idx = try_vm!(key.to_int());
                let Some(idx) = idx.to_usize() else { fault!() };
                match target {
                    StackItem::Array(a) | StackItem::Struct(a) => {
                        let mut list = a.borrow_mut();
                        if idx >= list.len() {
                            fault!();
                        }
                        list[idx] = val;
                    }
                    StackItem::Buffer(buf) => {
                        let b = try_vm!(val.to_int());
                        let Some(byte) = b.to_i32().filter(|&v| (-128..=255).contains(&v)) else {
                            fault!();
                        };
                        let mut raw = buf.borrow_mut();
                        if idx >= raw.len() {
                            fault!();
                        }
                        raw[idx] = byte as u8;
                    }
                    _ => fault!(),
                }
            }
            0xD1 => {
                // REVERSEITEMS
                match try_vm!(pop(&mut stack)) {
                    StackItem::Array(a) | StackItem::Struct(a) => a.borrow_mut().reverse(),
                    StackItem::Buffer(b) => b.borrow_mut().reverse(),
                    _ => fault!(),
                }
            }
            0xD2 => {
                // REMOVE
                let key = try_vm!(pop(&mut stack));
                let target = try_vm!(pop(&mut stack));
                let idx = try_vm!(key.to_int());
                let Some(idx) = idx.to_usize() else { fault!() };
                match target {
                    StackItem::Array(a) | StackItem::Struct(a) => {
                        let mut list = a.borrow_mut();
                        if idx >= list.len() {
                            fault!();
                        }
                        list.remove(idx);
                    }
                    _ => fault!(),
                }
            }
            0xD3 => {
                // CLEARITEMS
                match try_vm!(pop(&mut stack)) {
                    StackItem::Array(a) | StackItem::Struct(a) => a.borrow_mut().clear(),
                    _ => fault!(),
                }
            }
            0xD8 => {
                // ISNULL
                let item = try_vm!(pop(&mut stack));
                try_vm!(push(&mut stack, StackItem::Boolean(item.is_null())));
            }
            0xD9 => {
                // ISTYPE
                let ty = try_vm!(reader.u8(next_ip));
                next_ip += 1;
                let item = try_vm!(pop(&mut stack));
                try_vm!(push(&mut stack, StackItem::Boolean(item.type_byte() == ty)));
            }
            0xDB => {
                // CONVERT
                let ty = try_vm!(reader.u8(next_ip));
                next_ip += 1;
                let item = try_vm!(pop(&mut stack));
                let converted = match ty {
                    0x20 => StackItem::Boolean(try_vm!(item.to_bool())),
                    0x21 => {
                        let v = try_vm!(item.to_int());
                        try_vm!(check_int_size(&v));
                        StackItem::Integer(v)
                    }
                    0x28 => StackItem::ByteString(try_vm!(item.to_bytes())),
                    0x30 => StackItem::Buffer(Rc::new(RefCell::new(try_vm!(item.to_bytes())))),
                    0x40 => match item {
                        StackItem::Array(a) => StackItem::Array(a),
                        StackItem::Struct(s) => {
                            StackItem::Array(Rc::new(RefCell::new(s.borrow().clone())))
                        }
                        _ => fault!(),
                    },
                    0x41 => match item {
                        StackItem::Struct(s) => StackItem::Struct(s),
                        StackItem::Array(a) => {
                            StackItem::Struct(Rc::new(RefCell::new(a.borrow().clone())))
                        }
                        _ => fault!(),
                    },
                    _ => fault!(),
                };
                try_vm!(push(&mut stack, converted));
            }
            other => {
                return Err(VmVerifyError::UnsupportedOpcode(other));
            }
        }

        frame.ip = next_ip;
    }
}

/// Computes the deterministic commitment binding a verified transaction script
/// execution into the `zkNeo` public journal (`tx_exec_root`).
#[must_use]
pub fn hash_tx_execution_entry(
    tx_hash: &UInt256,
    vm_state: u8,
    gas_consumed_femto: u128,
    result_stack_hash: &UInt256,
) -> UInt256 {
    let mut buf = [0u8; 32 + 1 + 16 + 32];
    buf[0..32].copy_from_slice(tx_hash.as_ref());
    buf[32] = vm_state;
    buf[33..49].copy_from_slice(&gas_consumed_femto.to_le_bytes());
    buf[49..81].copy_from_slice(result_stack_hash.as_ref());
    hash256(&buf)
}
