//! Strict parser for the standard single-call NEP-17 transfer script.
//!
//! Parsing only proves that the script has the exact wallet-emitted shape. The
//! host must still check native-contract eligibility and execute all consensus
//! fees, witness checks, events, and failure semantics.
//!
//! Instruction decoding itself is delegated to
//! [`neo_vm::fast_path::InstructionCursor`]; this module owns only the NEP-17
//! interpretation of the decoded operands.

use neo_vm::fast_path::{EntryInstruction, FastPathError, FastPathResult};
use neo_vm::{OpCode, StackItem, interop_hash};
use num_bigint::BigInt;

/// Exact entry instruction count in a strictly parsed NEP-17 transfer script.
pub const NEP17_ENTRY_INSTRUCTION_COUNT: usize = 11;

/// Maximum entry instruction count in a relaxed NEP-17 transfer script (`ASSERT` + `RET`).
pub const MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT: usize = 12;

/// Tail instructions accepted after `SYSCALL System.Contract.Call` in a relaxed transfer script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferTail {
    /// Script ends immediately after `SYSCALL System.Contract.Call` (implicit `RET`).
    None,
    /// Script ends with an explicit `RET`.
    Ret,
    /// Script ends with `ASSERT` followed by implicit `RET`.
    Assert,
    /// Script ends with `ASSERT` followed by an explicit `RET`.
    AssertRet,
}

impl TransferTail {
    /// Returns whether the tail executes `OpCode::ASSERT`.
    #[inline]
    #[must_use]
    pub const fn has_assert(self) -> bool {
        matches!(self, Self::Assert | Self::AssertRet)
    }

    /// Returns whether the tail executes an explicit `OpCode::RET`.
    #[inline]
    #[must_use]
    pub const fn has_ret(self) -> bool {
        matches!(self, Self::Ret | Self::AssertRet)
    }

    /// Returns the number of explicit tail instructions executed.
    #[inline]
    #[must_use]
    pub const fn extra_instructions(self) -> u64 {
        (self.has_assert() as u64) + (self.has_ret() as u64)
    }
}

/// Parsed single-call NEP-17 transfer supporting relaxed `data` push and tail shapes.
#[derive(Debug, Clone)]
pub struct RelaxedTransferParams {
    /// Sender address, in Neo's 20-byte script-hash byte order.
    pub from: [u8; 20],
    /// Recipient address, in Neo's 20-byte script-hash byte order.
    pub to: [u8; 20],
    /// NEP-17 contract hash, in Neo's 20-byte script-hash byte order.
    pub contract_hash: [u8; 20],
    /// Canonical signed little-endian integer bytes (`0` has `amount_len == 0`).
    pub amount_bytes: [u8; 32],
    /// Byte length of canonical `amount_bytes` (`0..=32`).
    pub amount_len: u8,
    /// Inline signed `i128` value when `amount` fits in 16 bytes.
    pub amount_i128: Option<i128>,
    /// Opcode used to push the `data` argument.
    pub data_opcode: OpCode,
    /// Opcode used to push the `amount` argument.
    pub amount_opcode: OpCode,
    /// Tail sequence after `SYSCALL System.Contract.Call`.
    pub tail: TransferTail,
    /// Exact entry instructions present in the script, including any tail opcodes.
    pub entry_instructions: [EntryInstruction; MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT],
    /// Number of valid entries in `entry_instructions` (`10..=12`).
    pub entry_instruction_count: usize,
    /// Byte length of the entire entry script.
    pub entry_end_offset: usize,
}

impl RelaxedTransferParams {
    /// Losslessly converts a strictly parsed [`TransferParams`] into [`RelaxedTransferParams`].
    #[must_use]
    pub fn from_strict(strict: &TransferParams) -> Self {
        let placeholder = EntryInstruction {
            opcode: OpCode::NOP,
            offset: 0,
        };
        let mut entry_instructions = [placeholder; MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT];
        entry_instructions[..NEP17_ENTRY_INSTRUCTION_COUNT]
            .copy_from_slice(&strict.entry_instructions);
        Self {
            from: strict.from,
            to: strict.to,
            contract_hash: strict.contract_hash,
            amount_bytes: strict.amount_bytes,
            amount_len: strict.amount_len,
            amount_i128: strict.amount_i128,
            data_opcode: strict.entry_instructions[0].opcode,
            amount_opcode: strict.entry_instructions[1].opcode,
            tail: TransferTail::Assert,
            entry_instructions,
            entry_instruction_count: NEP17_ENTRY_INSTRUCTION_COUNT,
            entry_end_offset: strict.entry_end_offset,
        }
    }

    /// Returns the sender hash bytes.
    #[inline]
    #[must_use]
    pub fn from_bytes(&self) -> &[u8] {
        &self.from
    }

    /// Returns the recipient hash bytes.
    #[inline]
    #[must_use]
    pub fn to_bytes(&self) -> &[u8] {
        &self.to
    }

    /// Returns the contract hash bytes.
    #[inline]
    #[must_use]
    pub fn contract_hash_bytes(&self) -> &[u8] {
        &self.contract_hash
    }

    /// Returns the canonical signed little-endian integer bytes (`0` is empty).
    #[inline]
    #[must_use]
    pub fn amount_bytes(&self) -> &[u8] {
        &self.amount_bytes[..usize::from(self.amount_len)]
    }

    /// Returns the amount as `i128` when it fits without heap allocation.
    #[inline]
    #[must_use]
    pub const fn amount_i128(&self) -> Option<i128> {
        self.amount_i128
    }

    /// Returns the amount as the canonical VM integer stack item.
    #[must_use]
    pub fn amount_stack_item(&self) -> StackItem {
        if let Some(small) = self.amount_i128.and_then(|v| i64::try_from(v).ok()) {
            return StackItem::from_int(small);
        }
        StackItem::from_int(BigInt::from_signed_bytes_le(self.amount_bytes()))
    }

    /// Returns the relaxed `data` argument as the canonical VM stack item.
    #[must_use]
    pub fn data_stack_item(&self) -> StackItem {
        match self.data_opcode {
            OpCode::PUSHNULL => StackItem::null(),
            OpCode::PUSHM1 => StackItem::from_int(-1),
            op if op.byte() >= OpCode::PUSH0.byte() && op.byte() <= OpCode::PUSH16.byte() => {
                StackItem::from_int(i64::from(op.byte() - OpCode::PUSH0.byte()))
            }
            OpCode::PUSHDATA1 => StackItem::from_byte_string(Vec::new()),
            _ => StackItem::null(),
        }
    }

    /// Returns the entry instruction slice in execution order.
    #[inline]
    #[must_use]
    pub fn entry_instructions(&self) -> &[EntryInstruction] {
        &self.entry_instructions[..self.entry_instruction_count]
    }
}

/// Maximum leading `NOP` instructions handled by [`parse_trivial_ret_script`].
pub const MAX_TRIVIAL_RET_NOPS: usize = 64;

/// Parsed trivial `[]` / `RET` / `NOP* [RET]` script parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrivialRetParams {
    /// Number of leading `NOP` instructions.
    pub nop_count: u32,
    /// Whether the script ends with an explicit `OpCode::RET`.
    pub has_ret: bool,
}

/// Parses an empty script (`[]`), a bare `RET` (`[0x40]`), or up to 64 `NOP`
/// instructions optionally followed by a single `RET`.
#[inline]
pub fn parse_trivial_ret_script(script: &[u8]) -> Option<TrivialRetParams> {
    if script.len() == 1 && script[0] == OpCode::RET.byte() {
        return Some(TrivialRetParams {
            nop_count: 0,
            has_ret: true,
        });
    }
    if script.is_empty() {
        return Some(TrivialRetParams {
            nop_count: 0,
            has_ret: false,
        });
    }
    if script.len() > MAX_TRIVIAL_RET_NOPS + 1 {
        return None;
    }
    let (&last, prefix) = script.split_last()?;
    if prefix.iter().all(|&byte| byte == OpCode::NOP.byte()) {
        if last == OpCode::RET.byte() {
            return Some(TrivialRetParams {
                nop_count: prefix.len() as u32,
                has_ret: true,
            });
        }
        if last == OpCode::NOP.byte() && script.len() <= MAX_TRIVIAL_RET_NOPS {
            return Some(TrivialRetParams {
                nop_count: script.len() as u32,
                has_ret: false,
            });
        }
    }
    None
}

/// Parsed NEP-17 transfer parameters and canonical execution metadata stored
/// inline without heap allocations.
#[derive(Debug, Clone)]
pub struct TransferParams {
    /// Sender address, in Neo's 20-byte script-hash byte order.
    pub from: [u8; 20],
    /// Recipient address, in Neo's 20-byte script-hash byte order.
    pub to: [u8; 20],
    /// NEP-17 contract hash, in Neo's 20-byte script-hash byte order.
    pub contract_hash: [u8; 20],
    /// Canonical signed little-endian integer bytes (`0` has `amount_len == 0`).
    pub amount_bytes: [u8; 32],
    /// Byte length of canonical `amount_bytes` (`0..=32`).
    pub amount_len: u8,
    /// Inline signed `i128` value when `amount_len <= 16`.
    pub amount_i128: Option<i128>,
    /// Every entry instruction in execution order, including ASSERT.
    pub entry_instructions: [EntryInstruction; NEP17_ENTRY_INSTRUCTION_COUNT],
    /// Byte offset immediately after the final ASSERT.
    pub entry_end_offset: usize,
}

impl TransferParams {
    /// Returns the sender hash bytes.
    #[inline]
    #[must_use]
    pub fn from_bytes(&self) -> &[u8] {
        &self.from
    }

    /// Returns the recipient hash bytes.
    #[inline]
    #[must_use]
    pub fn to_bytes(&self) -> &[u8] {
        &self.to
    }

    /// Returns the contract hash bytes.
    #[inline]
    #[must_use]
    pub fn contract_hash_bytes(&self) -> &[u8] {
        &self.contract_hash
    }

    /// Returns the canonical signed little-endian integer bytes (`0` is empty).
    #[inline]
    #[must_use]
    pub fn amount_bytes(&self) -> &[u8] {
        &self.amount_bytes[..usize::from(self.amount_len)]
    }

    /// Returns the amount as `i128` when it fits without heap allocation.
    #[inline]
    #[must_use]
    pub const fn amount_i128(&self) -> Option<i128> {
        self.amount_i128
    }

    /// Returns the entry instruction slice in execution order.
    #[inline]
    #[must_use]
    pub fn entry_instructions(&self) -> &[EntryInstruction] {
        &self.entry_instructions
    }

    /// Returns the amount as the canonical VM integer stack item.
    #[must_use]
    pub fn amount_stack_item(&self) -> StackItem {
        if let Some(small) = self.amount_i128.and_then(|v| i64::try_from(v).ok()) {
            return StackItem::from_int(small);
        }
        StackItem::from_int(BigInt::from_signed_bytes_le(self.amount_bytes()))
    }
}

struct SliceCursor<'a> {
    script: &'a [u8],
    offset: usize,
    instructions: [EntryInstruction; NEP17_ENTRY_INSTRUCTION_COUNT],
    count: usize,
}

impl<'a> SliceCursor<'a> {
    #[inline]
    fn new(script: &'a [u8]) -> Self {
        let placeholder = EntryInstruction {
            opcode: OpCode::NOP,
            offset: 0,
        };
        Self {
            script,
            offset: 0,
            instructions: [placeholder; NEP17_ENTRY_INSTRUCTION_COUNT],
            count: 0,
        }
    }

    #[inline]
    fn read_byte(&mut self) -> FastPathResult<u8> {
        let byte = self.script.get(self.offset).copied().ok_or_else(|| {
            parse_error(format!(
                "Unexpected end of script at offset {}",
                self.offset
            ))
        })?;
        self.offset += 1;
        Ok(byte)
    }

    #[inline]
    fn read_opcode(&mut self) -> FastPathResult<(OpCode, usize)> {
        let offset = self.offset;
        let byte = self.read_byte()?;
        let opcode = OpCode::try_from(byte)
            .map_err(|_| parse_error(format!("Invalid opcode 0x{byte:02x} at offset {offset}")))?;
        debug_assert!(self.count < NEP17_ENTRY_INSTRUCTION_COUNT);
        self.instructions[self.count] = EntryInstruction { opcode, offset };
        self.count += 1;
        Ok((opcode, offset))
    }

    #[inline]
    fn expect_opcode(&mut self, expected: OpCode) -> FastPathResult<()> {
        let (opcode, offset) = self.read_opcode()?;
        if opcode != expected {
            return Err(parse_error(format!(
                "Expected opcode {expected:?} (0x{:02x}) at offset {offset}, got {opcode:?}",
                expected as u8
            )));
        }
        Ok(())
    }

    #[inline]
    fn read_pushdata1_slice(&mut self, field: &str) -> FastPathResult<&'a [u8]> {
        let (opcode, offset) = self.read_opcode()?;
        if opcode != OpCode::PUSHDATA1 {
            return Err(parse_error(format!(
                "Expected PUSHDATA1 for {field} at offset {offset}, got {opcode:?}"
            )));
        }
        let length = usize::from(self.read_byte()?);
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| parse_error(format!("PUSHDATA1 length overflow for {field}")))?;
        let data = self.script.get(self.offset..end).ok_or_else(|| {
            parse_error(format!(
                "PUSHDATA1 length {length} for {field} exceeds script bounds"
            ))
        })?;
        self.offset = end;
        Ok(data)
    }

    #[inline]
    fn read_integer_inline(&mut self) -> FastPathResult<([u8; 32], u8, Option<i128>)> {
        let (opcode, offset) = self.read_opcode()?;
        let mut amount_bytes = [0u8; 32];
        match opcode {
            OpCode::PUSHM1 => {
                amount_bytes[0] = 0xFF;
                Ok((amount_bytes, 1, Some(-1)))
            }
            OpCode::PUSH0 => Ok((amount_bytes, 0, Some(0))),
            opcode
                if opcode as u8 >= OpCode::PUSH1 as u8 && opcode as u8 <= OpCode::PUSH16 as u8 =>
            {
                let v = opcode as u8 - OpCode::PUSH0 as u8;
                amount_bytes[0] = v;
                Ok((amount_bytes, 1, Some(i128::from(v))))
            }
            opcode
                if opcode as u8 >= OpCode::PUSHINT8 as u8
                    && opcode as u8 <= OpCode::PUSHINT256 as u8 =>
            {
                let length = 1usize << (opcode as u8 - OpCode::PUSHINT8 as u8);
                let end = self
                    .offset
                    .checked_add(length)
                    .ok_or_else(|| parse_error("PUSHINT length overflow".to_string()))?;
                let raw = self.script.get(self.offset..end).ok_or_else(|| {
                    parse_error(format!(
                        "PUSHINT length {length} at offset {offset} exceeds script bounds"
                    ))
                })?;
                self.offset = end;
                Ok(canonicalize_signed_le(raw))
            }
            _ => Err(parse_error(format!(
                "Expected integer push at offset {offset}, got {opcode:?}"
            ))),
        }
    }

    #[inline]
    fn read_u32(&mut self) -> FastPathResult<u32> {
        let end = self
            .offset
            .checked_add(4)
            .ok_or_else(|| parse_error("u32 operand offset overflow".to_string()))?;
        let bytes: [u8; 4] = self
            .script
            .get(self.offset..end)
            .ok_or_else(|| parse_error("Truncated u32 operand".to_string()))?
            .try_into()
            .expect("slice length checked to four bytes");
        self.offset = end;
        Ok(u32::from_le_bytes(bytes))
    }
}

#[inline]
fn canonicalize_signed_le(raw: &[u8]) -> ([u8; 32], u8, Option<i128>) {
    let mut amount_bytes = [0u8; 32];
    if raw.is_empty() || raw.iter().all(|&b| b == 0) {
        return (amount_bytes, 0, Some(0));
    }
    let is_neg = (raw[raw.len() - 1] & 0x80) != 0;
    let mut len = raw.len();
    while len > 1 {
        let top = raw[len - 1];
        let prev_msb = (raw[len - 2] & 0x80) != 0;
        if (!is_neg && top == 0x00 && !prev_msb) || (is_neg && top == 0xFF && prev_msb) {
            len -= 1;
        } else {
            break;
        }
    }
    amount_bytes[..len].copy_from_slice(&raw[..len]);
    let amount_i128 = if len <= 16 {
        let fill = if is_neg { 0xFF } else { 0x00 };
        let mut ext = [fill; 16];
        ext[..len].copy_from_slice(&amount_bytes[..len]);
        Some(i128::from_le_bytes(ext))
    } else {
        None
    };
    (amount_bytes, len as u8, amount_i128)
}

/// Strict NEP-17 transfer script parser.
#[derive(Debug)]
pub struct Nep17Parser;

impl Nep17Parser {
    /// Parses the exact script emitted for a single wallet NEP-17 transfer
    /// without performing any heap allocations.
    ///
    /// PUSHDATA variants, non-null data, non-ALL call flags, extra calls, and
    /// trailing instructions are rejected so callers can safely fall back to
    /// the canonical VM before changing state.
    pub fn parse_transfer_script(script: &[u8]) -> FastPathResult<TransferParams> {
        let mut cursor = SliceCursor::new(script);
        // Wallet EmitTransfer pushes arguments in reverse logical order:
        // data, amount, to, from. PACK then produces [from, to, amount, data].
        cursor.expect_opcode(OpCode::PUSHNULL)?;
        let (amount_bytes, amount_len, amount_i128) = cursor.read_integer_inline()?;
        let to_slice = cursor.read_pushdata1_slice("to")?;
        let to: [u8; 20] = to_slice.try_into().map_err(|_| {
            parse_error(format!(
                "Invalid 'to' address length: expected 20, got {}",
                to_slice.len()
            ))
        })?;
        let from_slice = cursor.read_pushdata1_slice("from")?;
        let from: [u8; 20] = from_slice.try_into().map_err(|_| {
            parse_error(format!(
                "Invalid 'from' address length: expected 20, got {}",
                from_slice.len()
            ))
        })?;
        cursor.expect_opcode(OpCode::PUSH4)?;
        cursor.expect_opcode(OpCode::PACK)?;
        cursor.expect_opcode(OpCode::PUSH15)?;
        let method = cursor.read_pushdata1_slice("method")?;
        if method != b"transfer" {
            return Err(parse_error(format!(
                "Expected 'transfer' method, got: {:?}",
                String::from_utf8_lossy(method)
            )));
        }
        let contract_slice = cursor.read_pushdata1_slice("contract hash")?;
        let contract_hash: [u8; 20] = contract_slice.try_into().map_err(|_| {
            parse_error(format!(
                "Invalid contract hash length: expected 20, got {}",
                contract_slice.len()
            ))
        })?;
        cursor.expect_opcode(OpCode::SYSCALL)?;
        let syscall_hash = cursor.read_u32()?;
        let expected_hash = interop_hash("System.Contract.Call");
        if syscall_hash != expected_hash {
            return Err(parse_error(format!(
                "Expected System.Contract.Call hash 0x{expected_hash:08x}, got 0x{syscall_hash:08x}"
            )));
        }
        cursor.expect_opcode(OpCode::ASSERT)?;
        if cursor.offset != cursor.script.len() {
            return Err(parse_error(format!(
                "Trailing instruction or bytes at offset {}",
                cursor.offset
            )));
        }
        let entry_end_offset = cursor.offset;
        Ok(TransferParams {
            from,
            to,
            contract_hash,
            amount_bytes,
            amount_len,
            amount_i128,
            entry_instructions: cursor.instructions,
            entry_end_offset,
        })
    }

    /// Parses a single-call NEP-17 transfer allowing relaxed `data` pushes
    /// (`PUSHNULL`, `PUSHM1`, `PUSH0..=PUSH16`, or empty `PUSHDATA1`) and any
    /// canonical tail in `{[], [RET], [ASSERT], [ASSERT, RET]}`.
    pub fn parse_relaxed_transfer_script(script: &[u8]) -> FastPathResult<RelaxedTransferParams> {
        let placeholder = EntryInstruction {
            opcode: OpCode::NOP,
            offset: 0,
        };
        let mut instructions = [placeholder; MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT];
        let mut count = 0usize;
        let mut offset = 0usize;

        macro_rules! read_byte {
            () => {{
                let byte = script.get(offset).copied().ok_or_else(|| {
                    parse_error(format!("Unexpected end of script at offset {offset}"))
                })?;
                offset += 1;
                byte
            }};
        }
        macro_rules! read_op {
            () => {{
                let op_off = offset;
                let byte = read_byte!();
                let op = OpCode::try_from(byte).map_err(|_| {
                    parse_error(format!("Invalid opcode 0x{byte:02x} at offset {op_off}"))
                })?;
                debug_assert!(count < MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT);
                instructions[count] = EntryInstruction {
                    opcode: op,
                    offset: op_off,
                };
                count += 1;
                (op, op_off)
            }};
        }
        macro_rules! expect_op {
            ($expected:expr) => {{
                let (op, op_off) = read_op!();
                if op != $expected {
                    return Err(parse_error(format!(
                        "Expected opcode {:?} at offset {op_off}, got {op:?}",
                        $expected
                    )));
                }
            }};
        }
        macro_rules! read_pushdata1 {
            ($field:expr) => {{
                let (op, op_off) = read_op!();
                if op != OpCode::PUSHDATA1 {
                    return Err(parse_error(format!(
                        "Expected PUSHDATA1 for {} at offset {op_off}, got {op:?}",
                        $field
                    )));
                }
                let len = usize::from(read_byte!());
                let end = offset
                    .checked_add(len)
                    .ok_or_else(|| parse_error(format!("PUSHDATA1 overflow for {}", $field)))?;
                let slice = script.get(offset..end).ok_or_else(|| {
                    parse_error(format!(
                        "PUSHDATA1 length {len} exceeds bounds for {}",
                        $field
                    ))
                })?;
                offset = end;
                slice
            }};
        }

        // data: PUSHNULL, PUSHM1, PUSH0..=PUSH16, or empty PUSHDATA1 (0x0c 0x00)
        let (data_opcode, data_off) = read_op!();
        match data_opcode {
            OpCode::PUSHNULL | OpCode::PUSHM1 => {}
            op if op.byte() >= OpCode::PUSH0.byte() && op.byte() <= OpCode::PUSH16.byte() => {}
            OpCode::PUSHDATA1 => {
                let len = read_byte!();
                if len != 0 {
                    return Err(parse_error(format!(
                        "Relaxed transfer only accepts empty PUSHDATA1 data, got {len} bytes"
                    )));
                }
            }
            other => {
                return Err(parse_error(format!(
                    "Unsupported data opcode {other:?} at offset {data_off}"
                )));
            }
        }

        // amount: inline integer push
        let (amount_opcode, amt_off) = read_op!();
        let (amount_bytes, amount_len, amount_i128) = match amount_opcode {
            OpCode::PUSHM1 => canonicalize_signed_le(&[0xFF]),
            OpCode::PUSH0 => canonicalize_signed_le(&[]),
            op if op.byte() >= OpCode::PUSH1.byte() && op.byte() <= OpCode::PUSH16.byte() => {
                canonicalize_signed_le(&[op.byte() - OpCode::PUSH0.byte()])
            }
            op if op.byte() >= OpCode::PUSHINT8.byte()
                && op.byte() <= OpCode::PUSHINT256.byte() =>
            {
                let length = 1usize << (op.byte() - OpCode::PUSHINT8.byte());
                let end = offset
                    .checked_add(length)
                    .ok_or_else(|| parse_error("PUSHINT length overflow".to_string()))?;
                let raw = script.get(offset..end).ok_or_else(|| {
                    parse_error(format!(
                        "PUSHINT length {length} at offset {amt_off} exceeds script bounds"
                    ))
                })?;
                offset = end;
                canonicalize_signed_le(raw)
            }
            other => {
                return Err(parse_error(format!(
                    "Expected integer push at offset {amt_off}, got {other:?}"
                )));
            }
        };

        let to_slice = read_pushdata1!("to");
        let to: [u8; 20] = to_slice
            .try_into()
            .map_err(|_| parse_error("Invalid 'to' address length".to_string()))?;
        let from_slice = read_pushdata1!("from");
        let from: [u8; 20] = from_slice
            .try_into()
            .map_err(|_| parse_error("Invalid 'from' address length".to_string()))?;
        expect_op!(OpCode::PUSH4);
        expect_op!(OpCode::PACK);
        expect_op!(OpCode::PUSH15);
        let method = read_pushdata1!("method");
        if method != b"transfer" {
            return Err(parse_error("Expected 'transfer' method".to_string()));
        }
        let contract_slice = read_pushdata1!("contract hash");
        let contract_hash: [u8; 20] = contract_slice
            .try_into()
            .map_err(|_| parse_error("Invalid contract hash length".to_string()))?;
        expect_op!(OpCode::SYSCALL);
        let end = offset
            .checked_add(4)
            .ok_or_else(|| parse_error("u32 operand overflow".to_string()))?;
        let syscall_bytes: [u8; 4] = script
            .get(offset..end)
            .ok_or_else(|| parse_error("Truncated u32 operand".to_string()))?
            .try_into()
            .expect("four bytes");
        offset = end;
        let expected_hash = interop_hash("System.Contract.Call");
        if u32::from_le_bytes(syscall_bytes) != expected_hash {
            return Err(parse_error("Expected System.Contract.Call".to_string()));
        }

        let tail_slice = &script[offset..];
        let tail = match tail_slice {
            [] => TransferTail::None,
            [b] if *b == OpCode::RET.byte() => {
                instructions[count] = EntryInstruction {
                    opcode: OpCode::RET,
                    offset,
                };
                count += 1;
                TransferTail::Ret
            }
            [b] if *b == OpCode::ASSERT.byte() => {
                instructions[count] = EntryInstruction {
                    opcode: OpCode::ASSERT,
                    offset,
                };
                count += 1;
                TransferTail::Assert
            }
            [a, r] if *a == OpCode::ASSERT.byte() && *r == OpCode::RET.byte() => {
                instructions[count] = EntryInstruction {
                    opcode: OpCode::ASSERT,
                    offset,
                };
                count += 1;
                instructions[count] = EntryInstruction {
                    opcode: OpCode::RET,
                    offset: offset + 1,
                };
                count += 1;
                TransferTail::AssertRet
            }
            _ => {
                return Err(parse_error(format!(
                    "Unsupported trailing bytes at offset {offset}"
                )));
            }
        };

        Ok(RelaxedTransferParams {
            from,
            to,
            contract_hash,
            amount_bytes,
            amount_len,
            amount_i128,
            data_opcode,
            amount_opcode,
            tail,
            entry_instructions: instructions,
            entry_instruction_count: count,
            entry_end_offset: script.len(),
        })
    }

    /// Zero-allocation counterpart to [`Self::parse_relaxed_transfer_script`].
    ///
    /// Returns `None` without formatting error strings or allocating on the heap
    /// when `script` does not match the relaxed single-call NEP-17 template.
    #[must_use]
    pub fn parse_relaxed_transfer_script_opt(script: &[u8]) -> Option<RelaxedTransferParams> {
        let len = script.len();
        if !(86..=123).contains(&len) {
            return None;
        }
        let syscall_byte = OpCode::SYSCALL.byte();
        if script[len - 5] != syscall_byte
            && script[len - 6] != syscall_byte
            && script[len - 7] != syscall_byte
        {
            return None;
        }

        let placeholder = EntryInstruction {
            opcode: OpCode::NOP,
            offset: 0,
        };
        let mut instructions = [placeholder; MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT];
        let mut count = 0usize;
        let mut offset = 0usize;

        macro_rules! read_byte {
            () => {{
                let byte = *script.get(offset)?;
                offset += 1;
                byte
            }};
        }
        macro_rules! read_op {
            () => {{
                let op_off = offset;
                let byte = read_byte!();
                let op = OpCode::try_from(byte).ok()?;
                debug_assert!(count < MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT);
                instructions[count] = EntryInstruction {
                    opcode: op,
                    offset: op_off,
                };
                count += 1;
                op
            }};
        }
        macro_rules! expect_op {
            ($expected:expr) => {{
                if read_op!() != $expected {
                    return None;
                }
            }};
        }
        macro_rules! read_pushdata1 {
            () => {{
                if read_op!() != OpCode::PUSHDATA1 {
                    return None;
                }
                let field_len = usize::from(read_byte!());
                let end = offset.checked_add(field_len)?;
                let slice = script.get(offset..end)?;
                offset = end;
                slice
            }};
        }

        let data_opcode = read_op!();
        match data_opcode {
            OpCode::PUSHNULL | OpCode::PUSHM1 => {}
            op if op.byte() >= OpCode::PUSH0.byte() && op.byte() <= OpCode::PUSH16.byte() => {}
            OpCode::PUSHDATA1 => {
                if read_byte!() != 0 {
                    return None;
                }
            }
            _ => return None,
        }

        let amount_opcode = read_op!();
        let (amount_bytes, amount_len, amount_i128) = match amount_opcode {
            OpCode::PUSHM1 => canonicalize_signed_le(&[0xFF]),
            OpCode::PUSH0 => canonicalize_signed_le(&[]),
            op if op.byte() >= OpCode::PUSH1.byte() && op.byte() <= OpCode::PUSH16.byte() => {
                canonicalize_signed_le(&[op.byte() - OpCode::PUSH0.byte()])
            }
            op if op.byte() >= OpCode::PUSHINT8.byte()
                && op.byte() <= OpCode::PUSHINT256.byte() =>
            {
                let length = 1usize << (op.byte() - OpCode::PUSHINT8.byte());
                let end = offset.checked_add(length)?;
                let raw = script.get(offset..end)?;
                offset = end;
                canonicalize_signed_le(raw)
            }
            _ => return None,
        };

        let to: [u8; 20] = read_pushdata1!().try_into().ok()?;
        let from: [u8; 20] = read_pushdata1!().try_into().ok()?;
        expect_op!(OpCode::PUSH4);
        expect_op!(OpCode::PACK);
        expect_op!(OpCode::PUSH15);
        if read_pushdata1!() != b"transfer" {
            return None;
        }
        let contract_hash: [u8; 20] = read_pushdata1!().try_into().ok()?;
        expect_op!(OpCode::SYSCALL);
        let end = offset.checked_add(4)?;
        let syscall_bytes: [u8; 4] = script.get(offset..end)?.try_into().ok()?;
        offset = end;
        if u32::from_le_bytes(syscall_bytes) != interop_hash("System.Contract.Call") {
            return None;
        }

        let tail = match &script[offset..] {
            [] => TransferTail::None,
            [b] if *b == OpCode::RET.byte() => {
                instructions[count] = EntryInstruction {
                    opcode: OpCode::RET,
                    offset,
                };
                count += 1;
                TransferTail::Ret
            }
            [b] if *b == OpCode::ASSERT.byte() => {
                instructions[count] = EntryInstruction {
                    opcode: OpCode::ASSERT,
                    offset,
                };
                count += 1;
                TransferTail::Assert
            }
            [a, r] if *a == OpCode::ASSERT.byte() && *r == OpCode::RET.byte() => {
                instructions[count] = EntryInstruction {
                    opcode: OpCode::ASSERT,
                    offset,
                };
                count += 1;
                instructions[count] = EntryInstruction {
                    opcode: OpCode::RET,
                    offset: offset + 1,
                };
                count += 1;
                TransferTail::AssertRet
            }
            _ => return None,
        };

        Some(RelaxedTransferParams {
            from,
            to,
            contract_hash,
            amount_bytes,
            amount_len,
            amount_i128,
            data_opcode,
            amount_opcode,
            tail,
            entry_instructions: instructions,
            entry_instruction_count: count,
            entry_end_offset: len,
        })
    }
}

fn parse_error(message: String) -> FastPathError {
    FastPathError::ParseError(message)
}

#[cfg(test)]
pub(crate) fn standard_transfer_script(amount: i64) -> Vec<u8> {
    use neo_vm::ScriptBuilder;

    let mut builder = ScriptBuilder::new();
    builder.emit_opcode(OpCode::PUSHNULL);
    builder.emit_push_int(amount);
    builder.emit_push(&[2u8; 20]);
    builder.emit_push(&[1u8; 20]);
    builder.emit_push_int(4);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(15);
    builder.emit_push(b"transfer");
    builder.emit_push(&[3u8; 20]);
    builder
        .emit_syscall("System.Contract.Call")
        .expect("System.Contract.Call is valid");
    builder.emit_opcode(OpCode::ASSERT);
    builder.to_array()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_wallet_transfer_and_normalizes_amount() {
        for amount in [-1000, -1, 0, 1, 16, 100, 1000, i64::MAX] {
            let script = standard_transfer_script(amount);
            let params = Nep17Parser::parse_transfer_script(&script)
                .unwrap_or_else(|error| panic!("amount {amount}: {error}"));
            assert_eq!(params.from_bytes(), &[1u8; 20]);
            assert_eq!(params.to_bytes(), &[2u8; 20]);
            assert_eq!(params.contract_hash_bytes(), &[3u8; 20]);
            assert_eq!(params.amount_i128(), Some(i128::from(amount)));
            assert_eq!(
                params.amount_stack_item().as_int().unwrap(),
                BigInt::from(amount)
            );
            assert_eq!(
                params.entry_instructions.last().unwrap().opcode,
                OpCode::ASSERT
            );
            assert_eq!(params.entry_end_offset, script.len());
        }
        assert!(
            Nep17Parser::parse_transfer_script(&standard_transfer_script(0))
                .unwrap()
                .amount_bytes()
                .is_empty()
        );
    }

    #[test]
    fn rejects_wrong_hash_flags_assert_and_trailing_instructions() {
        let valid = standard_transfer_script(100);
        let syscall_offset = valid
            .windows(5)
            .position(|window| window[0] == OpCode::SYSCALL as u8)
            .expect("syscall");
        let mut wrong_hash = valid.clone();
        wrong_hash[syscall_offset + 1] ^= 1;
        assert!(Nep17Parser::parse_transfer_script(&wrong_hash).is_err());

        let push15 = valid
            .iter()
            .position(|byte| *byte == OpCode::PUSH15 as u8)
            .expect("call flags");
        let mut wrong_flags = valid.clone();
        wrong_flags[push15] = OpCode::PUSH14 as u8;
        assert!(Nep17Parser::parse_transfer_script(&wrong_flags).is_err());

        let mut missing_assert = valid.clone();
        missing_assert.pop();
        assert!(Nep17Parser::parse_transfer_script(&missing_assert).is_err());
        let mut trailing = valid;
        trailing.push(OpCode::RET as u8);
        assert!(Nep17Parser::parse_transfer_script(&trailing).is_err());
    }

    #[test]
    fn rejects_truncated_and_non_integer_amount_scripts() {
        let valid = standard_transfer_script(1000);
        for end in 0..valid.len() {
            assert!(Nep17Parser::parse_transfer_script(&valid[..end]).is_err());
        }

        let mut builder = neo_vm::ScriptBuilder::new();
        builder.emit_opcode(OpCode::PUSHNULL);
        builder.emit_push(&[100]);
        builder.emit_push(&[2u8; 20]);
        builder.emit_push(&[1u8; 20]);
        builder.emit_push_int(4);
        builder.emit_opcode(OpCode::PACK);
        builder.emit_push_int(15);
        builder.emit_push(b"transfer");
        builder.emit_push(&[3u8; 20]);
        builder.emit_syscall("System.Contract.Call").unwrap();
        builder.emit_opcode(OpCode::ASSERT);
        assert!(Nep17Parser::parse_transfer_script(&builder.to_array()).is_err());
    }
}
