//! Script - Neo VM bytecode representation.
//!
//! This module provides the `Script` type for representing and parsing
//! Neo Virtual Machine bytecode.
//!
//! ## Overview
//!
//! A `Script` wraps bytecode and provides:
//! - Instruction parsing and caching
//! - Bounds checking and validation
//! - Hash code caching for performance
//!
//! ## Strict vs Relaxed Mode
//!
//! - **Strict mode**: Validates all instructions on load (default)
//! - **Relaxed mode**: Allows lazy validation (useful for testing)
//!
//! ## Example
//!
//! ```rust,ignore
//! use neo_vm::Script;
//! use crate::OpCode;
//!
//! // Create a script from bytecode
//! let bytecode = vec![OpCode::PUSH1.byte(), OpCode::RET.byte()];
//! let script = Script::new(bytecode, false)?;
//!
//! // Iterate over instructions
//! for result in script.iter() {
//!     let (position, instruction): (usize, _) = result?;
//!     println!("{}: {:?}", position, instruction.opcode());
//! }
//! ```

use crate::Instruction;
use crate::error::VmError;
use crate::error::VmResult;
use crate::vm::packed_script::{PackedInsn, build_packed_table};
use crate::{instruction_jump_target, instruction_try_targets};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ptr;
use std::sync::{Arc, OnceLock};

/// Cache mapping lazily parsed byte offsets to immutable instructions.
///
/// The hot VM execution loop indexes the compact 8-byte `packed` table; slow
/// opcodes and metadata queries resolve `Instruction` structs on demand here.
type LazyInstructionMap = Arc<RwLock<HashMap<usize, Arc<Instruction>>>>;

/// Represents a script in the Neo VM.
///
/// # Performance
///
/// [`Script::new`] parses every instruction once and stores it by byte offset.
/// The hot `get_instruction()` path then indexes that table. Clones of the
/// script share the table.
///
/// Scripts created with relaxed / no-validation constructors use a
/// `RwLock<HashMap>` that lazily caches instructions on first access.
///
/// The hash code is computed eagerly at construction time to avoid any
/// synchronisation overhead on the `hash()` / `hash_code()` accessors.
///
/// Two scripts are equal when their bytecode is equal (neo-vm v3.11.3 compares
/// the HASH160 of both; bytes differ from that only on a hash collision).
#[derive(Debug)]
pub struct Script {
    /// Immutable script data shared by clones. The outer `Script` keeps a
    /// distinct identity, but cloning one no longer copies the byte code.
    script: Arc<[u8]>,

    /// Lazily cached parsed instructions (used for slow opcodes and disassembly).
    instructions: LazyInstructionMap,

    /// Compact 8-byte pre-decoded instruction table indexed by byte offset.
    /// Eagerly populated for [`Script::new`] / [`Script::from_shared`] and lazily
    /// populated on first fast-loop access for relaxed scripts.
    packed: OnceLock<Option<Arc<[PackedInsn]>>>,

    /// Whether strict mode is enabled
    strict_mode: bool,

    /// Eagerly computed hash code (no lock needed for reads).
    hash_code: u64,

    /// Lazily cached HASH160 of the script bytes (matches C# Neo.VM v3.11.3 `Script.ScriptHash`).
    script_hash: OnceLock<[u8; 20]>,
}

impl Clone for Script {
    fn clone(&self) -> Self {
        let script_hash = OnceLock::new();
        if let Some(&hash) = self.script_hash.get() {
            let _ = script_hash.set(hash);
        }
        let packed = OnceLock::new();
        if let Some(table) = self.packed.get() {
            let _ = packed.set(table.clone());
        }
        Self {
            script: Arc::clone(&self.script),
            instructions: self.instructions.clone(),
            packed,
            strict_mode: self.strict_mode,
            hash_code: self.hash_code,
            script_hash,
        }
    }
}

impl PartialEq for Script {
    fn eq(&self, other: &Self) -> bool {
        ptr::eq(self, other) || self.script == other.script
    }
}

impl Eq for Script {}

impl Hash for Script {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash_code.hash(state);
    }
}

/// Iterator over the instructions in a script.
#[derive(Debug)]
pub struct InstructionIterator<'a> {
    script: &'a Script,
    position: usize,
}

impl Iterator for InstructionIterator<'_> {
    type Item = VmResult<(usize, Arc<Instruction>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.position >= self.script.len() {
            return None;
        }

        match self.script.get_instruction(self.position) {
            Ok(instruction) => {
                let current_position = self.position;
                self.position += instruction.size();
                Some(Ok((current_position, instruction)))
            }
            Err(error) => Some(Err(error)),
        }
    }
}

impl Script {
    /// Returns whether strict bytecode boundary mode is enabled for this script.
    #[inline(always)]
    #[must_use]
    pub const fn is_strict(&self) -> bool {
        self.strict_mode
    }

    /// Returns the compact 8-byte packed instruction table when available.
    ///
    /// Scripts constructed via [`Script::new_relaxed`] or [`Script::new_from_bytes`]
    /// build the non-strict table lazily on first access so standalone VM loops
    /// execute inside the register-cached fast loop.
    #[inline(always)]
    pub(crate) fn packed_instructions(&self) -> Option<&Arc<[PackedInsn]>> {
        self.packed
            .get_or_init(|| build_packed_table(&self.script, false).ok())
            .as_ref()
    }

    /// Computes the hash code for the given script bytes.
    fn compute_hash(script: &[u8]) -> u64 {
        let mut hasher = DefaultHasher::new();
        script.hash(&mut hasher);
        hasher.finish()
    }

    /// Creates a new script with optional validation and strict mode.
    pub fn new(script: Vec<u8>, strict_mode: bool) -> VmResult<Self> {
        Self::new_shared(script.into(), strict_mode)
    }

    /// Creates a non-strict script from immutable shared bytes.
    ///
    /// This is used by the contract-script cache so its content key and parsed
    /// `Script` own the same allocation rather than retaining two byte copies.
    pub fn from_shared(script: Arc<[u8]>) -> VmResult<Self> {
        Self::new_shared(script, false)
    }

    fn new_shared(script: Arc<[u8]>, strict_mode: bool) -> VmResult<Self> {
        let hash_code = Self::compute_hash(&script);
        let packed_table = if strict_mode {
            Some(build_packed_table(&script, true).map_err(VmError::invalid_script_msg)?)
        } else {
            build_packed_table(&script, false).ok()
        };
        let packed = OnceLock::new();
        let _ = packed.set(packed_table);

        Ok(Self {
            script,
            instructions: Arc::new(RwLock::new(HashMap::new())),
            packed,
            strict_mode,
            hash_code,
            script_hash: OnceLock::new(),
        })
    }

    /// Creates a new script with default settings (non-strict mode).
    /// This provides backward compatibility for code expecting `Script::new(script)`.
    pub fn from(script: Vec<u8>) -> VmResult<Self> {
        Self::new(script, false)
    }

    /// Creates a new script without validation - backward compatibility with C# API
    /// This matches the C# Script(byte[] script) constructor exactly
    #[must_use]
    pub fn new_from_bytes(script: Vec<u8>) -> Self {
        let hash_code = Self::compute_hash(&script);
        Self {
            script: script.into(),
            instructions: Arc::new(RwLock::new(HashMap::new())),
            packed: OnceLock::new(),
            strict_mode: false,
            hash_code,
            script_hash: OnceLock::new(),
        }
    }

    /// Creates a new script without validation.
    #[must_use]
    pub fn new_relaxed(script: Vec<u8>) -> Self {
        let hash_code = Self::compute_hash(&script);
        Self {
            script: script.into(),
            instructions: Arc::new(RwLock::new(HashMap::new())),
            packed: OnceLock::new(),
            strict_mode: false,
            hash_code,
            script_hash: OnceLock::new(),
        }
    }

    /// Validates the script.
    pub fn validate(&self) -> VmResult<()> {
        crate::validate_script(&self.script, false)
            .map(|_| ())
            .map_err(VmError::invalid_script_msg)
    }

    /// Validates the script in strict mode.
    pub fn validate_strict(&self) -> VmResult<()> {
        if self.packed.get().and_then(Option::as_ref).is_none() {
            return Err(VmError::invalid_operation_msg(
                "validate_strict requires a validated packed instruction table",
            ));
        }

        crate::validate_script(&self.script, true)
            .map(|_| ())
            .map_err(VmError::invalid_script_msg)
    }

    /// Gets the instruction at the specified position.
    ///
    /// # Performance
    ///
    /// Scripts from [`Script::new`] index a shared table. Relaxed-mode scripts
    /// use a `RwLock`-guarded cache (read lock on hit, write lock on miss).
    pub fn get_instruction(&self, position: usize) -> VmResult<Arc<Instruction>> {
        if position >= self.script.len() {
            return Err(VmError::invalid_operation_msg(format!(
                "Position {position} is beyond script bounds"
            )));
        }

        if self.strict_mode
            && let Some(packed) = self.packed.get().and_then(Option::as_ref)
            && !packed[position].is_valid()
        {
            return Err(VmError::invalid_operation_msg(format!(
                "Position {position} is not an instruction boundary"
            )));
        }

        {
            let instructions = self.instructions.read();
            if let Some(instruction) = instructions.get(&position) {
                return Ok(Arc::clone(instruction));
            }
        }

        let instruction = Arc::new(Instruction::parse(&self.script, position)?);
        {
            let mut instructions = self.instructions.write();
            instructions.insert(position, Arc::clone(&instruction));
        }
        Ok(instruction)
    }

    /// Gets a byte at the specified position.
    pub fn get_byte(&self, position: usize) -> VmResult<u8> {
        if position >= self.script.len() {
            return Err(VmError::invalid_operation_msg(format!(
                "Position {position} is beyond script bounds"
            )));
        }

        Ok(self.script[position])
    }

    /// Gets a range of bytes from the script.
    pub fn range(&self, start: usize, end: usize) -> VmResult<Vec<u8>> {
        if start >= self.script.len() || end > self.script.len() || start > end {
            return Err(VmError::invalid_operation_msg(format!(
                "Range {start}..{end} is invalid"
            )));
        }

        Ok(self.script[start..end].to_vec())
    }

    /// Returns the script as a byte array.
    #[must_use]
    pub fn to_array(&self) -> Vec<u8> {
        self.script.to_vec()
    }

    /// Returns the script as a byte slice.
    /// This matches the C# implementation's `ToArray()` behavior exactly.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.script
    }

    /// Returns the length of the script.
    #[must_use]
    pub fn len(&self) -> usize {
        self.script.len()
    }

    /// Returns the length of the script - C# API compatibility
    /// This matches the C# Script.Length property exactly
    #[must_use]
    pub fn length(&self) -> usize {
        self.script.len()
    }

    /// Returns true if the script is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.script.is_empty()
    }

    /// Returns an iterator over the instructions in the script.
    ///
    /// # Returns
    ///
    /// An iterator over the instructions in the script
    #[must_use]
    pub const fn instructions(&self) -> InstructionIterator<'_> {
        InstructionIterator {
            script: self,
            position: 0,
        }
    }

    /// Calculates the offset for a jump instruction.
    ///
    /// # Arguments
    ///
    /// * `current_position` - The position of the jump instruction
    /// * `offset` - The jump offset from the current instruction
    ///
    /// # Returns
    ///
    /// The absolute position after the jump
    pub fn get_jump_offset(&self, current_position: usize, offset: i32) -> VmResult<usize> {
        let new_position = (current_position as i64) + i64::from(offset);

        if new_position < 0 || new_position >= self.script.len() as i64 {
            return Err(VmError::invalid_script_msg("Jump offset out of bounds"));
        }

        Ok(new_position as usize)
    }

    /// Calculates the hash of the script.
    ///
    /// # Returns
    ///
    /// The hash of the script as a byte array
    #[must_use]
    pub fn hash(&self) -> Vec<u8> {
        self.hash_code.to_le_bytes().to_vec()
    }

    /// Gets the hash code of the script.
    #[must_use]
    pub fn hash_code(&self) -> u64 {
        self.hash_code
    }

    /// Returns the cached `HASH160` (`RIPEMD160(SHA256(bytes))`) of the script
    /// bytecode (matches C# Neo.VM v3.11.3 `Script.ScriptHash`).
    #[must_use]
    pub fn script_hash(&self) -> [u8; 20] {
        *self
            .script_hash
            .get_or_init(|| neo_cryptography::Crypto::hash160(&self.script))
    }

    /// Calculates the jump target for a jump instruction.
    ///
    /// # Arguments
    ///
    /// * `instruction` - The jump instruction
    ///
    /// # Returns
    ///
    /// The absolute position of the jump target
    pub fn get_jump_target(&self, instruction: &Instruction) -> VmResult<usize> {
        let target =
            instruction_jump_target(instruction).map_err(VmError::invalid_instruction_msg)?;
        if target >= self.script.len() {
            return Err(VmError::invalid_script_msg("Jump offset out of bounds"));
        }
        Ok(target)
    }

    /// Calculates the try-catch-finally offsets for a TRY instruction.
    ///
    /// # Arguments
    ///
    /// * `instruction` - The TRY instruction
    ///
    /// # Returns
    ///
    /// A tuple of (`catch_offset`, `finally_offset`) as absolute positions
    pub fn get_try_offsets(&self, instruction: &Instruction) -> VmResult<(usize, usize)> {
        let (catch_position, finally_position) =
            instruction_try_targets(instruction).map_err(VmError::invalid_instruction_msg)?;
        if catch_position >= self.script.len() || finally_position >= self.script.len() {
            return Err(VmError::invalid_script_msg("Jump offset out of bounds"));
        }
        Ok((catch_position, finally_position))
    }

    /// Gets the next instruction position after the given position.
    ///
    /// # Arguments
    ///
    /// * `position` - The current instruction position
    ///
    /// # Returns
    ///
    /// A tuple of (instruction, `next_position`)
    pub fn get_next_instruction(&self, position: usize) -> VmResult<(Arc<Instruction>, usize)> {
        let instruction = self.get_instruction(position)?;
        let next_position = position + instruction.size();
        Ok((instruction, next_position))
    }
}

impl AsRef<[u8]> for Script {
    fn as_ref(&self) -> &[u8] {
        &self.script
    }
}

/// Extracts the 64-byte signature from a single-signature invocation script.
///
/// Such an invocation is exactly `PUSHDATA1 0x40 <64-byte signature>`, i.e. 66
/// bytes. The returned slice borrows from `invocation`; callers that need an
/// owned copy clone it explicitly.
///
/// This is the single definition of the layout: ledger witness validation and
/// consensus commit-signature recovery both delegate here instead of repeating
/// the `PUSHDATA1`/length checks.
pub fn parse_single_signature_invocation(invocation: &[u8]) -> Option<&[u8]> {
    const SIGNATURE_LEN: usize = 64;
    if invocation.len() != SIGNATURE_LEN + 2
        || invocation[0] != crate::OpCode::PUSHDATA1.byte()
        || invocation[1] != SIGNATURE_LEN as u8
    {
        return None;
    }
    Some(&invocation[2..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpCode;

    #[test]
    fn test_script_creation_and_validation() {
        // Create a valid script: PUSH1, PUSH2, ADD, RET
        let script_bytes = vec![
            OpCode::PUSH1.byte(),
            OpCode::PUSH2.byte(),
            OpCode::ADD.byte(),
            OpCode::RET.byte(),
        ];

        // Create without validation
        let script = Script::new_relaxed(script_bytes.clone());
        assert_eq!(script.len(), 4);

        // Create with validation
        let script = Script::new(script_bytes.clone(), true).unwrap();
        assert_eq!(script.len(), 4);

        // Get an instruction
        let instr = script.get_instruction(0).unwrap();
        assert_eq!(instr.opcode(), OpCode::PUSH1);

        let instr = script.get_instruction(1).unwrap();
        assert_eq!(instr.opcode(), OpCode::PUSH2);

        // Get a byte
        assert_eq!(script.get_byte(0).unwrap(), OpCode::PUSH1.byte());
        assert_eq!(script.get_byte(1).unwrap(), OpCode::PUSH2.byte());

        // Get a range
        assert_eq!(
            script.range(0, 2).expect("Operation failed"),
            vec![OpCode::PUSH1.byte(), OpCode::PUSH2.byte()]
        );

        let indexed = Script::new(script_bytes, false).expect("non-strict script");
        assert_eq!(indexed.get_instruction(0).unwrap().opcode(), OpCode::PUSH1);
        assert_eq!(
            indexed.clone().get_instruction(2).unwrap().opcode(),
            OpCode::ADD
        );

        // Test hash code
        let hash = script.hash_code();
        assert_ne!(hash, 0);

        // Test hash
        let hash_bytes = script.hash();
        assert_eq!(hash_bytes.len(), 8);
    }

    #[test]
    fn test_script_validation_with_invalid_jump() {
        // Create an invalid script: JMP with a target beyond the script bounds
        let script_bytes = vec![
            OpCode::JMP.byte(),
            0xFF, // Jump to a position well beyond the script
        ];

        // Create without validation should succeed
        let script = Script::new_relaxed(script_bytes.clone());
        assert_eq!(script.len(), 2);

        // Create with validation should fail
        let result = Script::new(script_bytes.clone(), true);
        assert!(result.is_err());
    }

    #[test]
    fn test_script_instruction_caching() {
        // Create a valid script: PUSH1, PUSH2, ADD, RET
        let script_bytes = vec![
            OpCode::PUSH1.byte(),
            OpCode::PUSH2.byte(),
            OpCode::ADD.byte(),
            OpCode::RET.byte(),
        ];

        // Create without validation
        let script = Script::new_relaxed(script_bytes.clone());

        // Get an instruction
        let instr1 = script.get_instruction(0).unwrap();
        assert_eq!(instr1.opcode(), OpCode::PUSH1);

        let instr2 = script.get_instruction(0).unwrap();
        assert_eq!(instr2.opcode(), OpCode::PUSH1);

        // The instructions should be the same object
        assert_eq!(instr1.pointer(), instr2.pointer());
        assert_eq!(instr1.opcode(), instr2.opcode());
    }

    #[test]
    fn eager_script_clone_shares_bytes_and_instructions() {
        let script = Script::from(vec![OpCode::PUSH1.byte(), OpCode::RET.byte()]).unwrap();
        let cloned = script.clone();

        assert_eq!(script.as_bytes().as_ptr(), cloned.as_bytes().as_ptr());
        assert!(Arc::ptr_eq(
            &script.get_instruction(0).unwrap(),
            &cloned.get_instruction(0).unwrap()
        ));
        assert_eq!(
            cloned.to_array(),
            vec![OpCode::PUSH1.byte(), OpCode::RET.byte()]
        );
    }

    #[test]
    fn script_hash_is_cached_hash160() {
        let empty = Script::new_relaxed(Vec::new());
        let expected = [
            0xB4, 0x72, 0xA2, 0x66, 0xD0, 0xBD, 0x89, 0xC1, 0x37, 0x06, 0xA4, 0x13, 0x2C, 0xCF,
            0xB1, 0x6F, 0x7C, 0x3B, 0x9F, 0xCB,
        ];
        assert_eq!(empty.script_hash(), expected);
        assert_eq!(empty.script_hash(), expected);

        let non_empty = Script::new_relaxed(vec![OpCode::PUSH1.byte(), OpCode::RET.byte()]);
        let hash = non_empty.script_hash();
        assert_eq!(
            hash,
            neo_cryptography::Crypto::hash160(non_empty.as_bytes())
        );
        assert_eq!(non_empty.clone().script_hash(), hash);
    }

    #[test]
    fn test_script_with_valid_jumps() {
        // Create a valid script with jumps
        let script_bytes = vec![
            OpCode::PUSH1.byte(),
            OpCode::JMP.byte(),
            0x02, // At position 1: jump to position 3 (offset from current instruction)
            OpCode::PUSH2.byte(),
            OpCode::ADD.byte(),
            OpCode::RET.byte(),
        ];

        // Create with validation
        let script = Script::new(script_bytes.clone(), true).unwrap();

        // Get the jump target
        let jump_instr = script.get_instruction(1).unwrap();
        let target = script.get_jump_target(&jump_instr).unwrap();

        // The target should be position 3
        assert_eq!(target, 3);

        // The instruction at the target should be PUSH2
        let target_instr = script.get_instruction(target).unwrap();
        assert_eq!(target_instr.opcode(), OpCode::PUSH2);
    }

    #[test]
    fn non_strict_script_allows_trailing_truncated_bytes_and_unaligned_jump() {
        use crate::VmState as VMState;
        use crate::execution_engine::ExecutionEngine;

        // 1. Valid RET followed by truncated PUSHINT16 operand byte (0x01 with no payload)
        let trailing_bytes = vec![
            OpCode::PUSH1.byte(),
            OpCode::RET.byte(),
            OpCode::PUSHINT16.byte(),
        ];
        assert!(Script::new(trailing_bytes.clone(), true).is_err());
        let non_strict =
            Script::new(trailing_bytes, false).expect("non-strict loads trailing bytes");
        let mut engine = ExecutionEngine::new(None);
        engine.load_script(non_strict, -1, 0).unwrap();
        assert_eq!(engine.execute(), VMState::HALT);
        assert_eq!(
            engine.result_stack().peek(0).unwrap().as_int().unwrap(),
            1.into()
        );

        // 2. Unaligned jump into the operand bytes of PUSHDATA1 [PUSH1, RET]
        // offset 0: JMP +4 -> lands at offset 4, which is inside PUSHDATA1's payload [PUSH2, RET]
        // offset 2: PUSHDATA1 (0x0C) len=2 payload=[PUSH2, RET]
        // offset 6: PUSH0 RET
        let mid_bytes = vec![
            OpCode::JMP.byte(),
            0x04,
            OpCode::PUSHDATA1.byte(),
            0x02,
            OpCode::PUSH2.byte(),
            OpCode::RET.byte(),
            OpCode::PUSH0.byte(),
            OpCode::RET.byte(),
        ];
        assert!(Script::new(mid_bytes.clone(), true).is_err());
        let non_strict_mid =
            Script::new(mid_bytes, false).expect("non-strict loads unaligned jump");
        let mut engine2 = ExecutionEngine::new(None);
        engine2.load_script(non_strict_mid, -1, 0).unwrap();
        assert_eq!(engine2.execute(), VMState::HALT);
        assert_eq!(
            engine2.result_stack().peek(0).unwrap().as_int().unwrap(),
            2.into()
        );
    }
}
