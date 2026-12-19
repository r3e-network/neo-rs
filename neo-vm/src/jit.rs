//! Background W^X Cranelift native JIT compiler for [`RegisterIrProgram`].
//!
//! Enforces the four consensus-safety red lines defined in `docs/ROADMAP_V1_0.md`:
//!
//! 1. **No synchronous compilation on the critical path**: [`BackgroundJitCompiler`]
//!    accepts jobs through a bounded non-blocking channel on a single background
//!    worker thread with per-job deadlines and a cached program cap.
//! 2. **No native recursion**: only pure-primitive [`RegisterIrProgram`] blocks
//!    (straight-line or structured forward/backward branches with an explicit
//!    dynamic `step_budget` counter) are compiled (zero calls, zero stack growth);
//!    any overflow, division by zero, `i64::MIN / -1`, step-budget exhaustion,
//!    or constant outside `i64` returns `0` so the caller seamlessly falls back
//!    to the canonical NeoVM interpreter.
//! 3. **Zero floating-point instructions**: only integer `I64` / `I8` IR ops are
//!    emitted (`F32` / `F64` are never constructed).
//! 4. **Strict `W^X` executable pages**: `JITModule::finalize_definitions()`
//!    transitions generated pages from writable to read-execute before the
//!    compiled entry pointer is ever published, and the module is never mutated
//!    afterwards.

#![allow(unsafe_code)]

use crate::interop_service::FAST_GAS_SLOW_OPCODE;
use crate::register_ir::{
    DEFAULT_MAX_IR_STEPS, MAX_INIT_LOCALS, MAX_VIRTUAL_REGS, RegOp, RegVal, RegisterIrProgram,
    RegisterIrResult, ZERO_GAS_TABLE,
};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet, VecDeque};
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TAG_INT: i64 = 0;
const TAG_BOOL: i64 = 1;

/// Default bounded job queue depth for [`BackgroundJitCompiler`].
pub const DEFAULT_JIT_QUEUE_CAPACITY: usize = 64;

/// Default maximum compiled programs retained in executable memory.
pub const DEFAULT_JIT_MAX_CACHED: usize = 1024;

/// Default deadline for compiling a queued program before dropping the job.
pub const DEFAULT_JIT_COMPILE_TIMEOUT: Duration = Duration::from_millis(250);

/// Error returned when a [`RegisterIrProgram`] cannot be JIT-compiled.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JitError {
    /// An immediate integer constant exceeds the signed 64-bit JIT fast lane.
    #[error("integer immediate exceeds i64 fast lane")]
    ImmediateOutOfRange,
    /// The target ISA or Cranelift module rejected compilation.
    #[error("cranelift JIT error: {0}")]
    Backend(String),
}

/// Raw C-ABI entry signature emitted by [`compile_register_ir`].
///
/// Arguments:
/// `(locals_vals, locals_tags, args_vals, args_tags, out_vals, out_tags, step_budget, opcode_femto, gas_budget, out_steps, out_gas)`.
/// Returns `1` on exact completion (writing actual executed NeoVM opcode count
/// to `out_steps` and exact femtoGAS spent to `out_gas`) or `0` to fall back
/// to the interpreter.
type JitEntryFn = unsafe extern "C" fn(
    *const i64,
    *const u8,
    *const i64,
    *const u8,
    *mut i64,
    *mut u8,
    u64,
    *const u64,
    u64,
    *mut u64,
    *mut u64,
) -> u8;

/// Owns the finalized `W^X` `JITModule` so executable pages stay valid for the
/// lifetime of every [`CompiledRegProgram`] handle referencing them, and
/// explicitly releases OS executable pages via `free_memory()` on final drop.
struct JitModuleOwner {
    module: ManuallyDrop<JITModule>,
}

// SAFETY: Once `finalize_definitions()` completes inside `compile_register_ir`,
// the module is never mutated again; it is only read/executed through the
// immutable `JitEntryFn` pointer and freed once the final `Arc` drops.
unsafe impl Send for JitModuleOwner {}
// SAFETY: Executing pure straight-line read-only W^X machine code with no
// shared mutable globals is safe across threads.
unsafe impl Sync for JitModuleOwner {}

impl Drop for JitModuleOwner {
    fn drop(&mut self) {
        // SAFETY: `cranelift_jit::JITModule` does NOT release OS executable
        // allocations (`mmap` / `VirtualAlloc`) on `Drop`; `ManuallyDrop::take`
        // moves the module out exactly once inside `Drop`, and the enclosing
        // `Arc<JitModuleOwner>` guarantees no live `CompiledRegProgram` holds a
        // callable pointer into these pages.
        let module = unsafe { ManuallyDrop::take(&mut self.module) };
        unsafe {
            module.free_memory();
        }
    }
}

/// A finalized, immutable, `W^X` native-code block compiled from [`RegisterIrProgram`].
pub struct CompiledRegProgram {
    _owner: Arc<JitModuleOwner>,
    entry: JitEntryFn,
    min_locals: usize,
    init_locals: usize,
    min_args: usize,
    output_len: usize,
    neovm_instruction_count: u64,
    has_branches: bool,
    opcode_bitmap: [u64; 4],
    /// Virtual-register count retained for diagnostics.
    pub reg_count: usize,
}

impl std::fmt::Debug for CompiledRegProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledRegProgram")
            .field("min_locals", &self.min_locals)
            .field("init_locals", &self.init_locals)
            .field("min_args", &self.min_args)
            .field("output_len", &self.output_len)
            .field("neovm_instruction_count", &self.neovm_instruction_count)
            .field("reg_count", &self.reg_count)
            .finish()
    }
}

impl CompiledRegProgram {
    /// Returns `true` when this compiled entry block has zero caller-supplied
    /// locals/args and fits within `max_instructions` and `max_stack_size`
    /// (accounting for any `INITSLOT`-allocated locals).
    #[inline]
    #[must_use]
    pub const fn matches_entry_limits(&self, max_instructions: u64, max_stack_size: usize) -> bool {
        self.min_locals == 0
            && self.min_args == 0
            && (self.has_branches || self.neovm_instruction_count <= max_instructions)
            && self.init_locals.saturating_add(self.reg_count) <= max_stack_size
    }

    /// Returns `true` when every NeoVM opcode executed by this block has a
    /// static fast-gas price in `opcode_femto`.
    #[inline]
    #[must_use]
    pub fn all_opcodes_fast_priced(&self, opcode_femto: &[u64; 256]) -> bool {
        for (word_idx, &word) in self.opcode_bitmap.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let opcode = (word_idx * 64) + bit;
                if opcode_femto[opcode] == crate::interop_service::FAST_GAS_SLOW_OPCODE {
                    return false;
                }
                bits &= bits - 1;
            }
        }
        true
    }

    /// Pre-allocated output register count for caller buffer reservation.
    #[inline]
    #[must_use]
    pub const fn output_len(&self) -> usize {
        self.output_len
    }

    /// Executes the finalized native program over `locals` and `args` into
    /// caller-owned `out` using [`DEFAULT_MAX_IR_STEPS`] and fixed stack buffers.
    #[must_use]
    pub fn execute_into(
        &self,
        locals: &[RegVal],
        args: &[RegVal],
        out: &mut Vec<RegVal>,
    ) -> Option<u64> {
        self.execute_into_with_budget(locals, args, DEFAULT_MAX_IR_STEPS, out)
    }

    /// Executes the finalized native program over `locals` and `args` into
    /// caller-owned `out` enforcing an exact dynamic `step_budget` on original
    /// NeoVM instructions executed (zero per-call heap allocation when `out`
    /// has capacity).
    ///
    /// Returns `Some(executed_neovm_instructions)` on exact completion, or `None`
    /// on overflow, division by zero, `i64::MIN / -1`, step-budget exhaustion,
    /// or missing slot so the caller falls back seamlessly to the canonical
    /// NeoVM engine.
    #[must_use]
    pub fn execute_into_with_budget(
        &self,
        locals: &[RegVal],
        args: &[RegVal],
        step_budget: u64,
        out: &mut Vec<RegVal>,
    ) -> Option<u64> {
        let (steps, _gas) = self.execute_into_with_budget_and_gas(
            locals,
            args,
            step_budget,
            &ZERO_GAS_TABLE,
            u64::MAX,
            out,
        )?;
        Some(steps)
    }

    /// Executes the finalized native program over `locals` and `args` into
    /// caller-owned `out` enforcing exact dynamic `step_budget` AND exact
    /// per-opcode femtoGAS `gas_budget` against `opcode_femto`.
    ///
    /// Returns `Some((executed_neovm_instructions, spent_femto))` on exact
    /// completion, or `None` on any slow opcode, overflow, division by zero,
    /// `i64::MIN / -1`, budget exhaustion, or missing slot.
    #[must_use]
    pub fn execute_into_with_budget_and_gas(
        &self,
        locals: &[RegVal],
        args: &[RegVal],
        step_budget: u64,
        opcode_femto: &[u64; 256],
        gas_budget: u64,
        out: &mut Vec<RegVal>,
    ) -> Option<(u64, u64)> {
        if locals.len() < self.min_locals
            || args.len() < self.min_args
            || self.min_locals > MAX_VIRTUAL_REGS
            || self.min_args > MAX_VIRTUAL_REGS
            || self.output_len > MAX_VIRTUAL_REGS
        {
            return None;
        }

        // Fixed stack buffers eliminate all 6 per-call heap allocations.
        let mut local_vals = [0i64; MAX_VIRTUAL_REGS];
        let mut local_tags = [0u8; MAX_VIRTUAL_REGS];
        for i in 0..self.min_locals {
            let (raw, tag) = encode_reg_val(locals[i])?;
            local_vals[i] = raw;
            local_tags[i] = tag;
        }

        let mut arg_vals = [0i64; MAX_VIRTUAL_REGS];
        let mut arg_tags = [0u8; MAX_VIRTUAL_REGS];
        for i in 0..self.min_args {
            let (raw, tag) = encode_reg_val(args[i])?;
            arg_vals[i] = raw;
            arg_tags[i] = tag;
        }

        let mut out_vals = [0i64; MAX_VIRTUAL_REGS];
        let mut out_tags = [0u8; MAX_VIRTUAL_REGS];
        let mut executed_steps: u64 = 0;
        let mut spent_gas: u64 = 0;

        // SAFETY:
        // - `_owner` keeps the finalized W^X `JITModule` alive for `&self`.
        // - `validate_ir_for_jit` bounds-checked every local/arg index against
        //   `min_locals`/`min_args` (<= MAX_VIRTUAL_REGS) and every output write
        //   against `output_len` (<= MAX_VIRTUAL_REGS).
        // - `opcode_femto` points to 256 contiguous `u64` entries (`opcode <= 255`).
        // - All stack arrays and output pointers are valid, aligned, and
        //   non-overlapping.
        let status = unsafe {
            (self.entry)(
                local_vals.as_ptr(),
                local_tags.as_ptr(),
                arg_vals.as_ptr(),
                arg_tags.as_ptr(),
                out_vals.as_mut_ptr(),
                out_tags.as_mut_ptr(),
                step_budget,
                opcode_femto.as_ptr(),
                gas_budget,
                &mut executed_steps,
                &mut spent_gas,
            )
        };

        if status != 1 {
            return None;
        }

        out.clear();
        out.reserve(self.output_len);
        for i in 0..self.output_len {
            let val = match out_tags[i] {
                0 => RegVal::Int(i128::from(out_vals[i])),
                1 => RegVal::Bool(out_vals[i] != 0),
                _ => {
                    out.clear();
                    return None;
                }
            };
            out.push(val);
        }

        Some((executed_steps, spent_gas))
    }

    /// Executes the finalized native program over `locals` and `args` with
    /// [`DEFAULT_MAX_IR_STEPS`].
    #[must_use]
    pub fn execute(&self, locals: &mut [RegVal], args: &mut [RegVal]) -> Option<RegisterIrResult> {
        self.execute_with_budget(locals, args, DEFAULT_MAX_IR_STEPS)
    }

    /// Executes the finalized native program over `locals` and `args` enforcing
    /// `step_budget`.
    #[must_use]
    pub fn execute_with_budget(
        &self,
        locals: &mut [RegVal],
        args: &mut [RegVal],
        step_budget: u64,
    ) -> Option<RegisterIrResult> {
        let mut stack = Vec::with_capacity(self.output_len);
        let count = self.execute_into_with_budget(locals, args, step_budget, &mut stack)?;
        Some(RegisterIrResult {
            stack,
            neovm_instruction_count: count,
        })
    }

    /// Exact number of original NeoVM instructions represented by this block.
    #[must_use]
    pub const fn neovm_instruction_count(&self) -> u64 {
        self.neovm_instruction_count
    }
}

#[inline]
fn encode_reg_val(v: RegVal) -> Option<(i64, u8)> {
    match v {
        RegVal::Int(i) => Some((i64::try_from(i).ok()?, 0)),
        RegVal::Bool(b) => Some((i64::from(b), 1)),
    }
}

/// Validates that every register, local/arg slot, branch target, and immediate
/// constant in `ir` stays inside the declared bounds before emitting Cranelift IR.
fn validate_ir_for_jit(ir: &RegisterIrProgram) -> Result<(), JitError> {
    let check_reg = |reg: u16| -> Result<(), JitError> {
        if usize::from(reg) >= ir.reg_count {
            return Err(JitError::Backend(format!(
                "register r{reg} out of range (reg_count={})",
                ir.reg_count
            )));
        }
        Ok(())
    };
    if ir.init_locals > MAX_INIT_LOCALS || (ir.init_locals > 0 && ir.min_locals > 0) {
        return Err(JitError::Backend(format!(
            "invalid local configuration (init_locals={}, min_locals={})",
            ir.init_locals, ir.min_locals
        )));
    }
    let local_slots = if ir.init_locals > 0 {
        ir.init_locals
    } else {
        ir.min_locals
    };
    let check_local = |slot: u8| -> Result<(), JitError> {
        if usize::from(slot) >= local_slots {
            return Err(JitError::Backend(format!(
                "local slot {slot} out of range (local_slots={local_slots})"
            )));
        }
        Ok(())
    };
    let check_arg = |slot: u8| -> Result<(), JitError> {
        if usize::from(slot) >= ir.min_args {
            return Err(JitError::Backend(format!(
                "arg slot {slot} out of range (min_args={})",
                ir.min_args
            )));
        }
        Ok(())
    };

    for &reg in &ir.live_stack {
        check_reg(reg)?;
    }
    for &op in &ir.ops {
        match op {
            RegOp::Step { .. } | RegOp::Ret => {}
            RegOp::LoadConstInt { dst, value } => {
                if i64::try_from(value).is_err() {
                    return Err(JitError::ImmediateOutOfRange);
                }
                check_reg(dst)?;
            }
            RegOp::LoadConstBool { dst, .. } => check_reg(dst)?,
            RegOp::Move { dst, src }
            | RegOp::Neg { dst, src }
            | RegOp::Abs { dst, src }
            | RegOp::Inc { dst, src }
            | RegOp::Dec { dst, src }
            | RegOp::BoolNot { dst, src }
            | RegOp::Nz { dst, src }
            | RegOp::Invert { dst, src }
            | RegOp::Sign { dst, src } => {
                check_reg(dst)?;
                check_reg(src)?;
            }
            RegOp::LoadLocal { dst, slot } => {
                check_reg(dst)?;
                check_local(slot)?;
            }
            RegOp::StoreLocal { slot, src } => {
                check_local(slot)?;
                check_reg(src)?;
            }
            RegOp::LoadArg { dst, slot } => {
                check_reg(dst)?;
                check_arg(slot)?;
            }
            RegOp::StoreArg { slot, src } => {
                check_arg(slot)?;
                check_reg(src)?;
            }
            RegOp::Add { dst, a, b }
            | RegOp::Sub { dst, a, b }
            | RegOp::Mul { dst, a, b }
            | RegOp::Div { dst, a, b }
            | RegOp::Mod { dst, a, b }
            | RegOp::BoolAnd { dst, a, b }
            | RegOp::BoolOr { dst, a, b }
            | RegOp::BitAnd { dst, a, b }
            | RegOp::BitOr { dst, a, b }
            | RegOp::BitXor { dst, a, b }
            | RegOp::Min { dst, a, b }
            | RegOp::Max { dst, a, b }
            | RegOp::Equal { dst, a, b }
            | RegOp::NotEqual { dst, a, b }
            | RegOp::NumEqual { dst, a, b }
            | RegOp::NumNotEqual { dst, a, b }
            | RegOp::Lt { dst, a, b }
            | RegOp::Le { dst, a, b }
            | RegOp::Gt { dst, a, b }
            | RegOp::Ge { dst, a, b } => {
                check_reg(dst)?;
                check_reg(a)?;
                check_reg(b)?;
            }
            RegOp::Within { dst, x, a, b } => {
                check_reg(dst)?;
                check_reg(x)?;
                check_reg(a)?;
                check_reg(b)?;
            }
            RegOp::Jump { target } => {
                if (target as usize) >= ir.ops.len() {
                    return Err(JitError::Backend(format!(
                        "branch target {target} out of range {}",
                        ir.ops.len()
                    )));
                }
            }
            RegOp::JumpIf { cond, target } | RegOp::JumpIfNot { cond, target } => {
                check_reg(cond)?;
                if (target as usize) >= ir.ops.len() {
                    return Err(JitError::Backend(format!(
                        "branch target {target} out of range {}",
                        ir.ops.len()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Compiles a straight-line [`RegisterIrProgram`] into immutable `W^X` machine code.
///
/// Only integer `I64`/`I8` Cranelift IR operations are emitted (zero FP, zero
/// calls, zero loops). Callers in production hot paths should submit jobs to
/// [`BackgroundJitCompiler`] instead of compiling synchronously.
pub fn compile_register_ir(ir: &RegisterIrProgram) -> Result<CompiledRegProgram, JitError> {
    if ir.reg_count > MAX_VIRTUAL_REGS
        || ir.min_locals > MAX_VIRTUAL_REGS
        || ir.min_args > MAX_VIRTUAL_REGS
        || ir.live_stack.len() > MAX_VIRTUAL_REGS
    {
        return Err(JitError::Backend(format!(
            "IR dimensions exceed MAX_VIRTUAL_REGS {MAX_VIRTUAL_REGS}"
        )));
    }
    // Pre-validate every immediate fits in `i64` and every register/slot/live-stack
    // index stays inside declared bounds before constructing the Cranelift module.
    validate_ir_for_jit(ir)?;

    let mut flag_builder = settings::builder();
    flag_builder
        .set("use_colocated_libcalls", "false")
        .map_err(|e| JitError::Backend(e.to_string()))?;
    flag_builder
        .set("is_pic", "false")
        .map_err(|e| JitError::Backend(e.to_string()))?;
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| JitError::Backend(e.to_string()))?;
    let isa_builder =
        cranelift_native::builder().map_err(|msg| JitError::Backend(msg.to_string()))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| JitError::Backend(e.to_string()))?;

    let builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    let mut module = JITModule::new(builder);
    let mut ctx = module.make_context();
    let target_config = module.target_config();
    let ptr_type = target_config.pointer_type();

    // (locals_vals, locals_tags, args_vals, args_tags, out_vals, out_tags, step_budget, opcode_femto, gas_budget, out_steps, out_gas) -> i8
    for _ in 0..6 {
        ctx.func.signature.params.push(AbiParam::new(ptr_type));
    }
    ctx.func.signature.params.push(AbiParam::new(types::I64));
    ctx.func.signature.params.push(AbiParam::new(ptr_type));
    ctx.func.signature.params.push(AbiParam::new(types::I64));
    ctx.func.signature.params.push(AbiParam::new(ptr_type));
    ctx.func.signature.params.push(AbiParam::new(ptr_type));
    ctx.func.signature.returns.push(AbiParam::new(types::I8));

    let func_id = module
        .declare_function("neovm_reg_ir", Linkage::Local, &ctx.func.signature)
        .map_err(|e| JitError::Backend(e.to_string()))?;

    let mut target_set = HashSet::new();
    for &op in &ir.ops {
        if let RegOp::Jump { target }
        | RegOp::JumpIf { target, .. }
        | RegOp::JumpIfNot { target, .. } = op
        {
            if (target as usize) >= ir.ops.len() {
                return Err(JitError::Backend(format!(
                    "branch target {target} out of range {}",
                    ir.ops.len()
                )));
            }
            target_set.insert(target as usize);
        }
    }

    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_block = fb.create_block();
        let exit_block = fb.create_block();
        let fallback_block = fb.create_block();
        let mut target_blocks: HashMap<usize, cranelift_codegen::ir::Block> = HashMap::new();
        for &target in &target_set {
            target_blocks.insert(target, fb.create_block());
        }

        fb.append_block_params_for_function_params(entry_block);
        fb.switch_to_block(entry_block);

        let locals_vals = fb.block_params(entry_block)[0];
        let locals_tags = fb.block_params(entry_block)[1];
        let args_vals = fb.block_params(entry_block)[2];
        let args_tags = fb.block_params(entry_block)[3];
        let out_vals = fb.block_params(entry_block)[4];
        let out_tags = fb.block_params(entry_block)[5];
        let step_budget = fb.block_params(entry_block)[6];
        let opcode_femto = fb.block_params(entry_block)[7];
        let gas_budget = fb.block_params(entry_block)[8];
        let out_steps = fb.block_params(entry_block)[9];
        let out_gas = fb.block_params(entry_block)[10];

        let mut val_vars = Vec::with_capacity(ir.reg_count);
        let mut tag_vars = Vec::with_capacity(ir.reg_count);
        let zero_i64 = fb.ins().iconst(types::I64, 0);
        let zero_i8 = fb.ins().iconst(types::I8, 0);
        let steps_var = fb.declare_var(types::I64);
        fb.def_var(steps_var, zero_i64);
        let gas_var = fb.declare_var(types::I64);
        fb.def_var(gas_var, zero_i64);
        let slow_opcode_sentinel = fb.ins().iconst(types::I64, FAST_GAS_SLOW_OPCODE as i64);
        for _ in 0..ir.reg_count {
            let vv = fb.declare_var(types::I64);
            let tv = fb.declare_var(types::I8);
            fb.def_var(vv, zero_i64);
            fb.def_var(tv, zero_i8);
            val_vars.push(vv);
            tag_vars.push(tv);
        }

        // Local/arg stores inside straight-line or branching IR keep local shadow
        // variables so we never mutate caller buffers on a fallback. Leading
        // `INITSLOT` locals are initialized directly to zero (definite
        // initialization is statically guaranteed by `RegisterIrProgram::lower`).
        let local_slots = if ir.init_locals > 0 {
            ir.init_locals
        } else {
            ir.min_locals
        };
        let mut local_val_vars = Vec::with_capacity(local_slots);
        let mut local_tag_vars = Vec::with_capacity(local_slots);
        for slot in 0..local_slots {
            let lv = fb.declare_var(types::I64);
            let lt = fb.declare_var(types::I8);
            if ir.init_locals > 0 {
                fb.def_var(lv, zero_i64);
                fb.def_var(lt, zero_i8);
            } else {
                let off_v = (slot * 8) as i32;
                let off_t = slot as i32;
                let v = fb
                    .ins()
                    .load(types::I64, MemFlagsData::new(), locals_vals, off_v);
                let t = fb
                    .ins()
                    .load(types::I8, MemFlagsData::new(), locals_tags, off_t);
                fb.def_var(lv, v);
                fb.def_var(lt, t);
            }
            local_val_vars.push(lv);
            local_tag_vars.push(lt);
        }

        let mut arg_val_vars = Vec::with_capacity(ir.min_args);
        let mut arg_tag_vars = Vec::with_capacity(ir.min_args);
        for slot in 0..ir.min_args {
            let av = fb.declare_var(types::I64);
            let at = fb.declare_var(types::I8);
            let off_v = (slot * 8) as i32;
            let off_t = slot as i32;
            let v = fb
                .ins()
                .load(types::I64, MemFlagsData::new(), args_vals, off_v);
            let t = fb
                .ins()
                .load(types::I8, MemFlagsData::new(), args_tags, off_t);
            fb.def_var(av, v);
            fb.def_var(at, t);
            arg_val_vars.push(av);
            arg_tag_vars.push(at);
        }

        let tag_int = fb.ins().iconst(types::I8, TAG_INT);
        let tag_bool = fb.ins().iconst(types::I8, TAG_BOOL);
        let one_i64 = fb.ins().iconst(types::I64, 1);
        let neg_one_i64 = fb.ins().iconst(types::I64, -1);
        let i64_min = fb.ins().iconst(types::I64, i64::MIN);

        let guard_branch = |fb: &mut FunctionBuilder<'_>, bad: cranelift_codegen::ir::Value| {
            let next = fb.create_block();
            fb.ins().brif(bad, fallback_block, &[], next, &[]);
            fb.switch_to_block(next);
        };

        let mut terminated = false;
        for (op_idx, &op) in ir.ops.iter().enumerate() {
            if let Some(&blk) = target_blocks.get(&op_idx) {
                if !terminated {
                    fb.ins().jump(blk, &[]);
                }
                fb.switch_to_block(blk);
                terminated = false;
            } else if terminated {
                continue;
            }
            match op {
                RegOp::Step { count, opcode } => {
                    let cur_steps = fb.use_var(steps_var);
                    let inc = fb.ins().iconst(types::I64, i64::from(count));
                    let (next_steps, ovf) = fb.ins().uadd_overflow(cur_steps, inc);
                    let over = fb
                        .ins()
                        .icmp(IntCC::UnsignedGreaterThan, next_steps, step_budget);
                    let bad_steps = fb.ins().bor(ovf, over);

                    let op_off = i32::from(opcode) * 8;
                    let op_cost =
                        fb.ins()
                            .load(types::I64, MemFlagsData::new(), opcode_femto, op_off);
                    let is_slow = fb.ins().icmp(IntCC::Equal, op_cost, slow_opcode_sentinel);
                    let (step_gas, mul_ovf) = if count == 1 {
                        let f_zero = fb.ins().iconst(types::I8, 0);
                        (op_cost, f_zero)
                    } else {
                        let hi = fb.ins().umulhi(op_cost, inc);
                        let m_ovf = fb.ins().icmp(IntCC::NotEqual, hi, zero_i64);
                        let prod = fb.ins().imul(op_cost, inc);
                        (prod, m_ovf)
                    };
                    let cur_gas = fb.use_var(gas_var);
                    let (next_gas, gas_ovf) = fb.ins().uadd_overflow(cur_gas, step_gas);
                    let gas_over = fb
                        .ins()
                        .icmp(IntCC::UnsignedGreaterThan, next_gas, gas_budget);
                    let gas_bad1 = fb.ins().bor(is_slow, mul_ovf);
                    let gas_bad2 = fb.ins().bor(gas_ovf, gas_over);
                    let gas_bad = fb.ins().bor(gas_bad1, gas_bad2);
                    let bad = fb.ins().bor(bad_steps, gas_bad);
                    guard_branch(&mut fb, bad);
                    fb.def_var(steps_var, next_steps);
                    fb.def_var(gas_var, next_gas);
                }
                RegOp::LoadConstInt { dst, value } => {
                    let c = fb.ins().iconst(types::I64, value as i64);
                    fb.def_var(val_vars[dst as usize], c);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::LoadConstBool { dst, value } => {
                    let c = fb.ins().iconst(types::I64, i64::from(value));
                    fb.def_var(val_vars[dst as usize], c);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::Move { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let t = fb.use_var(tag_vars[src as usize]);
                    fb.def_var(val_vars[dst as usize], v);
                    fb.def_var(tag_vars[dst as usize], t);
                }
                RegOp::LoadLocal { dst, slot } => {
                    let v = fb.use_var(local_val_vars[slot as usize]);
                    let t = fb.use_var(local_tag_vars[slot as usize]);
                    fb.def_var(val_vars[dst as usize], v);
                    fb.def_var(tag_vars[dst as usize], t);
                }
                RegOp::StoreLocal { slot, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let t = fb.use_var(tag_vars[src as usize]);
                    fb.def_var(local_val_vars[slot as usize], v);
                    fb.def_var(local_tag_vars[slot as usize], t);
                }
                RegOp::LoadArg { dst, slot } => {
                    let v = fb.use_var(arg_val_vars[slot as usize]);
                    let t = fb.use_var(arg_tag_vars[slot as usize]);
                    fb.def_var(val_vars[dst as usize], v);
                    fb.def_var(tag_vars[dst as usize], t);
                }
                RegOp::StoreArg { slot, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let t = fb.use_var(tag_vars[src as usize]);
                    fb.def_var(arg_val_vars[slot as usize], v);
                    fb.def_var(arg_tag_vars[slot as usize], t);
                }
                RegOp::Add { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let (res, ovf) = fb.ins().sadd_overflow(va, vb);
                    guard_branch(&mut fb, ovf);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Sub { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let (res, ovf) = fb.ins().ssub_overflow(va, vb);
                    guard_branch(&mut fb, ovf);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Mul { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let (res, ovf) = fb.ins().smul_overflow(va, vb);
                    guard_branch(&mut fb, ovf);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Div { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let is_zero = fb.ins().icmp(IntCC::Equal, vb, zero_i64);
                    let is_min = fb.ins().icmp(IntCC::Equal, va, i64_min);
                    let is_neg1 = fb.ins().icmp(IntCC::Equal, vb, neg_one_i64);
                    let min_div_neg1 = fb.ins().band(is_min, is_neg1);
                    let bad = fb.ins().bor(is_zero, min_div_neg1);
                    guard_branch(&mut fb, bad);
                    let res = fb.ins().sdiv(va, vb);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Mod { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let is_zero = fb.ins().icmp(IntCC::Equal, vb, zero_i64);
                    let is_min = fb.ins().icmp(IntCC::Equal, va, i64_min);
                    let is_neg1 = fb.ins().icmp(IntCC::Equal, vb, neg_one_i64);
                    let min_div_neg1 = fb.ins().band(is_min, is_neg1);
                    let bad = fb.ins().bor(is_zero, min_div_neg1);
                    guard_branch(&mut fb, bad);
                    let res = fb.ins().srem(va, vb);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Neg { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let is_min = fb.ins().icmp(IntCC::Equal, v, i64_min);
                    guard_branch(&mut fb, is_min);
                    let res = fb.ins().ineg(v);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Abs { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let is_min = fb.ins().icmp(IntCC::Equal, v, i64_min);
                    guard_branch(&mut fb, is_min);
                    let neg = fb.ins().ineg(v);
                    let is_neg = fb.ins().icmp(IntCC::SignedLessThan, v, zero_i64);
                    let res = fb.ins().select(is_neg, neg, v);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Inc { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let (res, ovf) = fb.ins().sadd_overflow(v, one_i64);
                    guard_branch(&mut fb, ovf);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Dec { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let (res, ovf) = fb.ins().ssub_overflow(v, one_i64);
                    guard_branch(&mut fb, ovf);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::BoolNot { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let is_zero = fb.ins().icmp(IntCC::Equal, v, zero_i64);
                    let res = fb.ins().select(is_zero, one_i64, zero_i64);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::BoolAnd { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let ba = fb.ins().icmp(IntCC::NotEqual, va, zero_i64);
                    let bb = fb.ins().icmp(IntCC::NotEqual, vb, zero_i64);
                    let both = fb.ins().band(ba, bb);
                    let res = fb.ins().select(both, one_i64, zero_i64);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::BoolOr { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let ba = fb.ins().icmp(IntCC::NotEqual, va, zero_i64);
                    let bb = fb.ins().icmp(IntCC::NotEqual, vb, zero_i64);
                    let either = fb.ins().bor(ba, bb);
                    let res = fb.ins().select(either, one_i64, zero_i64);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::Nz { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let nz = fb.ins().icmp(IntCC::NotEqual, v, zero_i64);
                    let res = fb.ins().select(nz, one_i64, zero_i64);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::BitAnd { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let res = fb.ins().band(va, vb);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::BitOr { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let res = fb.ins().bor(va, vb);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::BitXor { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let res = fb.ins().bxor(va, vb);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Invert { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let res = fb.ins().bnot(v);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Sign { dst, src } => {
                    let v = fb.use_var(val_vars[src as usize]);
                    let is_pos = fb.ins().icmp(IntCC::SignedGreaterThan, v, zero_i64);
                    let is_neg = fb.ins().icmp(IntCC::SignedLessThan, v, zero_i64);
                    let pos_or_zero = fb.ins().select(is_pos, one_i64, zero_i64);
                    let res = fb.ins().select(is_neg, neg_one_i64, pos_or_zero);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Min { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let lt = fb.ins().icmp(IntCC::SignedLessThan, va, vb);
                    let res = fb.ins().select(lt, va, vb);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Max { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let gt = fb.ins().icmp(IntCC::SignedGreaterThan, va, vb);
                    let res = fb.ins().select(gt, va, vb);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_int);
                }
                RegOp::Within { dst, x, a, b } => {
                    let vx = fb.use_var(val_vars[x as usize]);
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let ge_a = fb.ins().icmp(IntCC::SignedGreaterThanOrEqual, vx, va);
                    let lt_b = fb.ins().icmp(IntCC::SignedLessThan, vx, vb);
                    let ok = fb.ins().band(ge_a, lt_b);
                    let res = fb.ins().select(ok, one_i64, zero_i64);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::Equal { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let ta = fb.use_var(tag_vars[a as usize]);
                    let tb = fb.use_var(tag_vars[b as usize]);
                    let val_eq = fb.ins().icmp(IntCC::Equal, va, vb);
                    let tag_eq = fb.ins().icmp(IntCC::Equal, ta, tb);
                    let eq = fb.ins().band(val_eq, tag_eq);
                    let res = fb.ins().select(eq, one_i64, zero_i64);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::NotEqual { dst, a, b } => {
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let ta = fb.use_var(tag_vars[a as usize]);
                    let tb = fb.use_var(tag_vars[b as usize]);
                    let val_eq = fb.ins().icmp(IntCC::Equal, va, vb);
                    let tag_eq = fb.ins().icmp(IntCC::Equal, ta, tb);
                    let eq = fb.ins().band(val_eq, tag_eq);
                    let res = fb.ins().select(eq, zero_i64, one_i64);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::NumEqual { dst, a, b }
                | RegOp::NumNotEqual { dst, a, b }
                | RegOp::Lt { dst, a, b }
                | RegOp::Le { dst, a, b }
                | RegOp::Gt { dst, a, b }
                | RegOp::Ge { dst, a, b } => {
                    let cc = match op {
                        RegOp::NumEqual { .. } => IntCC::Equal,
                        RegOp::NumNotEqual { .. } => IntCC::NotEqual,
                        RegOp::Lt { .. } => IntCC::SignedLessThan,
                        RegOp::Le { .. } => IntCC::SignedLessThanOrEqual,
                        RegOp::Gt { .. } => IntCC::SignedGreaterThan,
                        RegOp::Ge { .. } => IntCC::SignedGreaterThanOrEqual,
                        _ => unreachable!(),
                    };
                    let va = fb.use_var(val_vars[a as usize]);
                    let vb = fb.use_var(val_vars[b as usize]);
                    let cmp = fb.ins().icmp(cc, va, vb);
                    let res = fb.ins().select(cmp, one_i64, zero_i64);
                    fb.def_var(val_vars[dst as usize], res);
                    fb.def_var(tag_vars[dst as usize], tag_bool);
                }
                RegOp::Jump { target } => {
                    let blk = target_blocks[&(target as usize)];
                    fb.ins().jump(blk, &[]);
                    terminated = true;
                }
                RegOp::JumpIf { cond, target } => {
                    let v = fb.use_var(val_vars[cond as usize]);
                    let is_true = fb.ins().icmp(IntCC::NotEqual, v, zero_i64);
                    let target_blk = target_blocks[&(target as usize)];
                    let fall_blk = fb.create_block();
                    fb.ins().brif(is_true, target_blk, &[], fall_blk, &[]);
                    fb.switch_to_block(fall_blk);
                }
                RegOp::JumpIfNot { cond, target } => {
                    let v = fb.use_var(val_vars[cond as usize]);
                    let is_false = fb.ins().icmp(IntCC::Equal, v, zero_i64);
                    let target_blk = target_blocks[&(target as usize)];
                    let fall_blk = fb.create_block();
                    fb.ins().brif(is_false, target_blk, &[], fall_blk, &[]);
                    fb.switch_to_block(fall_blk);
                }
                RegOp::Ret => {
                    fb.ins().jump(exit_block, &[]);
                    terminated = true;
                }
            }
        }

        if !terminated {
            fb.ins().jump(exit_block, &[]);
        }

        fb.switch_to_block(exit_block);
        for (i, &reg) in ir.live_stack.iter().enumerate() {
            let v = fb.use_var(val_vars[reg as usize]);
            let t = fb.use_var(tag_vars[reg as usize]);
            fb.ins()
                .store(MemFlagsData::new(), v, out_vals, (i * 8) as i32);
            fb.ins().store(MemFlagsData::new(), t, out_tags, i as i32);
        }
        let final_steps = fb.use_var(steps_var);
        fb.ins()
            .store(MemFlagsData::new(), final_steps, out_steps, 0);
        let final_gas = fb.use_var(gas_var);
        fb.ins().store(MemFlagsData::new(), final_gas, out_gas, 0);
        let ok_ret = fb.ins().iconst(types::I8, 1);
        fb.ins().return_(&[ok_ret]);

        fb.switch_to_block(fallback_block);
        let fb_ret = fb.ins().iconst(types::I8, 0);
        fb.ins().return_(&[fb_ret]);

        fb.seal_all_blocks();
        fb.finalize(target_config);
    }

    module
        .define_function(func_id, &mut ctx)
        .map_err(|e| JitError::Backend(e.to_string()))?;
    module.clear_context(&mut ctx);
    // W^X: transition generated pages to read-execute before publishing any pointer.
    module
        .finalize_definitions()
        .map_err(|e| JitError::Backend(e.to_string()))?;

    let raw_ptr = module.get_finalized_function(func_id);
    // SAFETY: `raw_ptr` was just produced and W^X-finalized for `func_id` whose
    // Cranelift signature exactly matches `JitEntryFn`.
    let entry: JitEntryFn = unsafe { std::mem::transmute::<*const u8, JitEntryFn>(raw_ptr) };

    let mut opcode_bitmap = [0u64; 4];
    for op in &ir.ops {
        if let crate::register_ir::RegOp::Step { opcode, .. } = *op {
            opcode_bitmap[(opcode as usize) / 64] |= 1u64 << ((opcode as usize) % 64);
        }
    }
    Ok(CompiledRegProgram {
        _owner: Arc::new(JitModuleOwner {
            module: ManuallyDrop::new(module),
        }),
        entry,
        min_locals: ir.min_locals,
        init_locals: ir.init_locals,
        min_args: ir.min_args,
        output_len: ir.live_stack.len(),
        neovm_instruction_count: ir.neovm_instruction_count,
        has_branches: ir.has_branches,
        opcode_bitmap,
        reg_count: ir.reg_count,
    })
}

/// Cache key binding compiled machine code to exact script & execution rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JitCacheKey {
    /// Script hash (or SHA-256 of raw bytecode).
    pub script_hash: [u8; 32],
    /// Active hardfork bitmask.
    pub hardfork_mask: u32,
    /// Digest of execution limits affecting semantics/gas.
    pub limits_digest: u64,
}

struct CompileJob {
    key: JitCacheKey,
    ir: RegisterIrProgram,
    deadline: Instant,
}

/// Asynchronous background single-thread W^X JIT compiler.
///
/// Critical-path execution only performs a non-blocking cache lookup (`get`) or
/// bounded `try_send` (`submit`), eliminating synchronous JIT-bomb DoS.
pub struct BackgroundJitCompiler {
    tx: Option<SyncSender<CompileJob>>,
    cache: Arc<RwLock<HashMap<JitCacheKey, Arc<CompiledRegProgram>>>>,
    inflight: Arc<RwLock<HashSet<JitCacheKey>>>,
    compile_timeout: Duration,
    max_cached: usize,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for BackgroundJitCompiler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundJitCompiler")
            .field("cached_count", &self.cache.read().len())
            .field("max_cached", &self.max_cached)
            .field("compile_timeout", &self.compile_timeout)
            .finish()
    }
}

impl BackgroundJitCompiler {
    /// Spawns a single low-priority background compilation thread.
    pub fn spawn(queue_capacity: usize, max_cached: usize, compile_timeout: Duration) -> Self {
        let cap = queue_capacity.max(1);
        let max_cached = max_cached.max(1);
        let (tx, rx) = mpsc::sync_channel::<CompileJob>(cap);
        let cache = Arc::new(RwLock::new(HashMap::new()));
        let order = Arc::new(RwLock::new(VecDeque::<JitCacheKey>::new()));
        let inflight = Arc::new(RwLock::new(HashSet::new()));
        let cache_bg = Arc::clone(&cache);
        let order_bg = Arc::clone(&order);
        let inflight_bg = Arc::clone(&inflight);

        let worker = thread::Builder::new()
            .name("neo-vm-jit".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if Instant::now() > job.deadline {
                        inflight_bg.write().remove(&job.key);
                        continue;
                    }
                    if let Ok(compiled) = compile_register_ir(&job.ir) {
                        let mut evicted: Vec<Arc<CompiledRegProgram>> = Vec::new();
                        {
                            let mut map = cache_bg.write();
                            let mut fifo = order_bg.write();
                            if !map.contains_key(&job.key) {
                                while map.len() >= max_cached {
                                    if let Some(oldest) = fifo.pop_front() {
                                        if let Some(old_prog) = map.remove(&oldest) {
                                            evicted.push(old_prog);
                                        }
                                    } else {
                                        evicted.extend(map.drain().map(|(_, v)| v));
                                        break;
                                    }
                                }
                                fifo.push_back(job.key);
                            }
                            map.insert(job.key, Arc::new(compiled));
                        }
                        // Drop evicted programs outside locks so `free_memory()`
                        // never executes while holding cache write locks.
                        drop(evicted);
                    }
                    inflight_bg.write().remove(&job.key);
                }
            })
            .ok();

        Self {
            tx: worker.as_ref().map(|_| tx),
            cache,
            inflight,
            compile_timeout,
            max_cached,
            worker,
        }
    }

    /// Creates a compiler with conservative production defaults.
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::spawn(
            DEFAULT_JIT_QUEUE_CAPACITY,
            DEFAULT_JIT_MAX_CACHED,
            DEFAULT_JIT_COMPILE_TIMEOUT,
        )
    }

    /// Non-blocking cache lookup for an already-finalized W^X native block.
    #[must_use]
    pub fn get(&self, key: &JitCacheKey) -> Option<Arc<CompiledRegProgram>> {
        self.cache.read().get(key).cloned()
    }

    /// Submits a lowered IR program for background compilation without blocking.
    ///
    /// Returns `true` if queued, or `false` if already cached, in flight, full,
    /// or over the cache cap.
    pub fn submit(&self, key: JitCacheKey, ir: RegisterIrProgram) -> bool {
        if self.cache.read().contains_key(&key) {
            return false;
        }
        {
            let mut set = self.inflight.write();
            if !set.insert(key) {
                return false;
            }
        }
        let Some(tx) = &self.tx else {
            self.inflight.write().remove(&key);
            return false;
        };
        let job = CompileJob {
            key,
            ir,
            deadline: Instant::now() + self.compile_timeout,
        };
        match tx.try_send(job) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.inflight.write().remove(&key);
                false
            }
        }
    }

    /// Number of finalized programs currently cached in executable memory.
    #[must_use]
    pub fn cached_count(&self) -> usize {
        self.cache.read().len()
    }

    /// Executes `ir` using a cached W^X native block if available; otherwise
    /// submits `ir` for non-blocking background compilation and immediately
    /// executes `ir` through the deterministic interpreter.
    ///
    /// Guarantees identical semantics and instruction counts across cold-miss
    /// and warm-hit executions without ever compiling on the critical path.
    #[must_use]
    pub fn execute_with_jit_or_ir(
        &self,
        key: JitCacheKey,
        ir: &RegisterIrProgram,
        locals: &mut [RegVal],
        args: &mut [RegVal],
    ) -> Option<RegisterIrResult> {
        if let Some(compiled) = self.get(&key) {
            return compiled.execute(locals, args);
        }
        let _ = self.submit(key, ir.clone());
        ir.execute(locals, args)
    }

    /// Executes `ir` into `out` using a cached W^X native block if available,
    /// otherwise queues non-blocking background compilation and interprets `ir`.
    /// Returns `Some(executed_neovm_instruction_count)` on exact completion.
    #[must_use]
    pub fn execute_into_with_jit_or_ir(
        &self,
        key: JitCacheKey,
        ir: &RegisterIrProgram,
        locals: &mut [RegVal],
        args: &mut [RegVal],
        step_budget: u64,
        out: &mut Vec<RegVal>,
    ) -> Option<u64> {
        let (steps, _gas) = self.execute_into_with_jit_or_ir_and_gas(
            key,
            ir,
            locals,
            args,
            step_budget,
            &ZERO_GAS_TABLE,
            u64::MAX,
            out,
        )?;
        Some(steps)
    }

    /// Executes `ir` into `out` enforcing both `step_budget` and exact
    /// per-opcode femtoGAS `gas_budget` against `opcode_femto`, using a cached
    /// W^X native block if warm or queueing background compilation while
    /// interpreting `ir`.
    /// Returns `Some((executed_neovm_instructions, spent_femto))` on completion.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn execute_into_with_jit_or_ir_and_gas(
        &self,
        key: JitCacheKey,
        ir: &RegisterIrProgram,
        locals: &mut [RegVal],
        args: &mut [RegVal],
        step_budget: u64,
        opcode_femto: &[u64; 256],
        gas_budget: u64,
        out: &mut Vec<RegVal>,
    ) -> Option<(u64, u64)> {
        if let Some(compiled) = self.get(&key) {
            return compiled.execute_into_with_budget_and_gas(
                locals,
                args,
                step_budget,
                opcode_femto,
                gas_budget,
                out,
            );
        }
        let _ = self.submit(key, ir.clone());
        let (res, gas) =
            ir.execute_with_budget_and_gas(locals, args, step_budget, opcode_femto, gas_budget)?;
        out.clear();
        out.extend(res.stack);
        Some((res.neovm_instruction_count, gas))
    }
}

impl Drop for BackgroundJitCompiler {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutionEngine, OpCode, Script, VmState as VMState};
    use num_traits::ToPrimitive;

    #[test]
    fn jit_matches_register_ir_and_canonical_neovm() {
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
            // Strict EQUAL vs coercive NUMEQUAL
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
            // Bitwise, SIGN, MIN, MAX, WITHIN, DIV, MOD, ABS, INC, DEC, BOOLAND/OR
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
                OpCode::PUSH9.byte(),
                OpCode::PUSH2.byte(),
                OpCode::DIV.byte(),
                OpCode::PUSH9.byte(),
                OpCode::PUSH2.byte(),
                OpCode::MOD.byte(),
                OpCode::RET.byte(),
            ],
        ];

        for bytes in scripts {
            let script = Script::new(bytes, false).expect("script");
            let ir = RegisterIrProgram::lower(&script).expect("lower");
            let ir_res = ir.execute(&mut [], &mut []).expect("ir exec");
            let compiled = compile_register_ir(&ir).expect("jit compile");
            let jit_res = compiled.execute(&mut [], &mut []).expect("jit exec");
            assert_eq!(jit_res, ir_res);

            let mut engine = ExecutionEngine::new(None);
            engine.load_script(script, -1, 0).expect("load");
            assert_eq!(engine.execute(), VMState::HALT);
            let vm_stack = engine.result_stack();
            assert_eq!(vm_stack.len(), jit_res.stack.len());
            for (idx, reg_val) in jit_res.stack.iter().enumerate() {
                let item = vm_stack.peek(vm_stack.len() - 1 - idx).expect("peek");
                match *reg_val {
                    RegVal::Int(expected) => {
                        assert_eq!(item.as_int().unwrap().to_i128().unwrap(), expected);
                    }
                    RegVal::Bool(expected) => {
                        assert_eq!(item.as_bool().unwrap(), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn jit_falls_back_on_div_zero_and_overflow() {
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
        let ir = RegisterIrProgram::lower(&div_zero).unwrap();
        let compiled = compile_register_ir(&ir).unwrap();
        assert!(compiled.execute(&mut [], &mut []).is_none());

        let add_ovf = Script::new(
            vec![
                OpCode::LDARG0.byte(),
                OpCode::INC.byte(),
                OpCode::RET.byte(),
            ],
            false,
        )
        .unwrap();
        let ir_ovf = RegisterIrProgram::lower(&add_ovf).unwrap();
        let compiled_ovf = compile_register_ir(&ir_ovf).unwrap();
        assert!(
            compiled_ovf
                .execute(&mut [], &mut [RegVal::Int(i128::from(i64::MAX))])
                .is_none()
        );
        let ok = compiled_ovf
            .execute(&mut [], &mut [RegVal::Int(41)])
            .expect("normal input succeeds");
        assert_eq!(ok.stack, vec![RegVal::Int(42)]);
    }

    #[test]
    fn background_jit_compiles_off_critical_path() {
        let script = Script::new(
            vec![
                OpCode::PUSH6.byte(),
                OpCode::PUSH7.byte(),
                OpCode::MUL.byte(),
                OpCode::RET.byte(),
            ],
            false,
        )
        .unwrap();
        let ir = RegisterIrProgram::lower(&script).unwrap();
        let key = JitCacheKey {
            script_hash: [0xAB; 32],
            hardfork_mask: 0xFF,
            limits_digest: 1,
        };
        let compiler = BackgroundJitCompiler::with_defaults();
        assert!(compiler.submit(key, ir));

        let start = Instant::now();
        let compiled = loop {
            if let Some(p) = compiler.get(&key) {
                break p;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "background JIT timed out"
            );
            thread::sleep(Duration::from_millis(5));
        };
        let res = compiled.execute(&mut [], &mut []).expect("exec");
        assert_eq!(res.stack, vec![RegVal::Int(42)]);
        assert_eq!(res.neovm_instruction_count, 4);

        // Cold-miss -> background compile -> warm-hit helper returns identical output.
        let key2 = JitCacheKey {
            script_hash: [0xCD; 32],
            hardfork_mask: 0xFF,
            limits_digest: 2,
        };
        let ir2 = RegisterIrProgram::lower(&script).unwrap();
        let cold = compiler
            .execute_with_jit_or_ir(key2, &ir2, &mut [], &mut [])
            .expect("cold ir exec");
        let start2 = Instant::now();
        while compiler.get(&key2).is_none() {
            assert!(start2.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        let warm = compiler
            .execute_with_jit_or_ir(key2, &ir2, &mut [], &mut [])
            .expect("warm jit exec");
        assert_eq!(cold, warm);
    }

    #[test]
    fn jit_matches_canonical_neovm_across_1000_seeded_blocks() {
        // Deterministic SplitMix64 generator covering arithmetic, bitwise,
        // comparisons, booleans, and stack permutations without external deps.
        let mut seed: u64 = 0x5EED_CAFE_2026_1219;
        let mut next_u64 = || {
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let bin_ops = [
            OpCode::ADD,
            OpCode::SUB,
            OpCode::MUL,
            OpCode::DIV,
            OpCode::MOD,
            OpCode::AND,
            OpCode::OR,
            OpCode::XOR,
            OpCode::MIN,
            OpCode::MAX,
            OpCode::LT,
            OpCode::LE,
            OpCode::GT,
            OpCode::GE,
            OpCode::EQUAL,
            OpCode::NOTEQUAL,
            OpCode::NUMEQUAL,
            OpCode::NUMNOTEQUAL,
            OpCode::BOOLAND,
            OpCode::BOOLOR,
        ];
        let un_ops = [
            OpCode::NEGATE,
            OpCode::ABS,
            OpCode::INC,
            OpCode::DEC,
            OpCode::SIGN,
            OpCode::INVERT,
            OpCode::NZ,
            OpCode::NOT,
        ];

        let mut compared = 0usize;
        let mut fell_back = 0usize;
        for _case in 0..1000 {
            let mut bytes = Vec::with_capacity(32);
            let mut depth = 0usize;
            let push_count = 2 + (next_u64() as usize % 3);
            for _ in 0..push_count {
                match next_u64() % 10 {
                    0 => bytes.push(OpCode::PUSHT.byte()),
                    1 => bytes.push(OpCode::PUSHF.byte()),
                    2 => bytes.push(OpCode::PUSHM1.byte()),
                    3 => bytes.push(OpCode::PUSH0.byte()),
                    4 => {
                        let v = (next_u64() as i64).clamp(-1_000_000, 1_000_000);
                        bytes.push(OpCode::PUSHINT64.byte());
                        bytes.extend_from_slice(&v.to_le_bytes());
                    }
                    _ => {
                        let k = (next_u64() % 17) as u8;
                        bytes.push(OpCode::PUSH0.byte() + k);
                    }
                }
                depth += 1;
            }
            let steps = 1 + (next_u64() as usize % 6);
            for _ in 0..steps {
                if depth >= 2 && next_u64() % 3 != 0 {
                    let op = bin_ops[next_u64() as usize % bin_ops.len()];
                    bytes.push(op.byte());
                    depth -= 1;
                } else {
                    let op = un_ops[next_u64() as usize % un_ops.len()];
                    bytes.push(op.byte());
                }
            }
            bytes.push(OpCode::RET.byte());

            let script = Script::new(bytes, false).expect("valid script");
            let ir = RegisterIrProgram::lower(&script).expect("straight-line IR lowers");
            let compiled = compile_register_ir(&ir).expect("jit compiles");
            let ir_res = ir.execute(&mut [], &mut []);
            let jit_res = compiled.execute(&mut [], &mut []);

            let Some(jit_out) = jit_res else {
                // Overflow / div-zero / i64::MIN / -1 must safely fall back.
                fell_back += 1;
                continue;
            };
            assert_eq!(Some(jit_out.clone()), ir_res, "JIT diverged from IR");

            let mut engine = ExecutionEngine::new(None);
            engine.load_script(script, -1, 0).expect("load");
            assert_eq!(engine.execute(), VMState::HALT);
            let vm_stack = engine.result_stack();
            assert_eq!(vm_stack.len(), jit_out.stack.len());
            for (idx, reg_val) in jit_out.stack.iter().enumerate() {
                let item = vm_stack.peek(vm_stack.len() - 1 - idx).expect("peek");
                match *reg_val {
                    RegVal::Int(expected) => {
                        assert_eq!(item.as_int().unwrap().to_i128().unwrap(), expected);
                    }
                    RegVal::Bool(expected) => {
                        assert_eq!(item.as_bool().unwrap(), expected);
                    }
                }
            }
            compared += 1;
        }
        assert!(
            compared > 800,
            "expected >800 JIT-compared scripts, got {compared} (fell_back={fell_back})"
        );
    }

    #[test]
    fn jit_executes_branches_bounded_loops_and_enforces_step_budget() {
        // Countdown sum loop (1..=10 = 55) with backward branch.
        let loop_script = vec![
            OpCode::PUSH0.byte(),
            OpCode::PUSH10.byte(),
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
        let script = Script::new(loop_script, false).expect("script");
        let ir = RegisterIrProgram::lower(&script).expect("loop lowers");
        assert!(ir.has_branches);
        let ir_res = ir.execute(&mut [], &mut []).expect("ir exec");
        let compiled = compile_register_ir(&ir).expect("jit compile");
        let jit_res = compiled.execute(&mut [], &mut []).expect("jit exec");
        assert_eq!(jit_res, ir_res);
        assert_eq!(jit_res.stack, vec![RegVal::Int(55)]);

        let mut engine = ExecutionEngine::new(None);
        engine.load_script(script, -1, 0).expect("load");
        assert_eq!(engine.execute(), VMState::HALT);
        assert_eq!(
            jit_res.neovm_instruction_count,
            engine.instructions_executed
        );
        assert_eq!(
            engine
                .result_stack()
                .peek(0)
                .unwrap()
                .as_int()
                .unwrap()
                .to_i128()
                .unwrap(),
            55
        );

        // Tight budget and conditional infinite loop both safely fall back (`None`).
        assert!(compiled.execute_with_budget(&mut [], &mut [], 10).is_none());
        let inf = Script::new(vec![OpCode::JMP.byte(), 0], false).unwrap();
        assert!(RegisterIrProgram::lower(&inf).is_none());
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
        let spin_ir = RegisterIrProgram::lower(&spin).unwrap();
        let spin_jit = compile_register_ir(&spin_ir).unwrap();
        assert!(spin_jit.execute_with_budget(&mut [], &mut [], 50).is_none());
    }

    #[test]
    fn background_jit_evicts_and_frees_modules_and_integrates_with_execution_engine() {
        // 1. Bounded FIFO cache evicts old programs cleanly (invoking `free_memory()`).
        let compiler = Arc::new(BackgroundJitCompiler::spawn(32, 4, Duration::from_secs(5)));
        for n in 1i32..=12 {
            let mut bytes = vec![OpCode::PUSHINT32.byte()];
            bytes.extend_from_slice(&n.to_le_bytes());
            bytes.push(OpCode::PUSH1.byte());
            bytes.push(OpCode::ADD.byte());
            bytes.push(OpCode::RET.byte());
            let script = Script::new(bytes, false).expect("script");
            let ir = RegisterIrProgram::lower(&script).expect("lower");
            let key = JitCacheKey {
                script_hash: neo_cryptography::Crypto::sha256(script.as_bytes()),
                hardfork_mask: 0,
                limits_digest: 0,
            };
            assert!(compiler.submit(key, ir));
        }
        // Wait briefly for the background worker to compile and evict.
        let deadline = Instant::now() + Duration::from_secs(5);
        while compiler.inflight.read().len() > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(compiler.cached_count(), 4);

        // 2. `ExecutionEngine::execute()` wires directly into `BackgroundJitCompiler`.
        let engine_jit = Arc::new(BackgroundJitCompiler::with_defaults());
        let bytes = vec![
            OpCode::PUSH10.byte(),
            OpCode::PUSH7.byte(),
            OpCode::ADD.byte(),
            OpCode::PUSH3.byte(),
            OpCode::MUL.byte(),
            OpCode::RET.byte(),
        ];
        let script = Script::new(bytes, false).expect("script");
        let mut engine_cold = ExecutionEngine::new(None);
        engine_cold.set_jit_compiler(Some(Arc::clone(&engine_jit)));
        engine_cold
            .load_script(script.clone(), -1, 0)
            .expect("load");
        assert_eq!(engine_cold.execute(), VMState::HALT);
        assert_eq!(engine_cold.instructions_executed, 6);
        assert_eq!(engine_cold.arena_stats().resets, 0);
        assert_eq!(engine_cold.arena_stats().peak_bytes, 0);
        assert_eq!(
            engine_cold
                .result_stack()
                .peek(0)
                .unwrap()
                .as_int()
                .unwrap()
                .to_i128()
                .unwrap(),
            51
        );

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while engine_jit.cached_count() == 0 && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(engine_jit.cached_count(), 1);

        let mut engine_warm = ExecutionEngine::new(None);
        engine_warm.set_jit_compiler(Some(Arc::clone(&engine_jit)));
        engine_warm.load_script(script, -1, 0).expect("load");
        assert_eq!(engine_warm.execute(), VMState::HALT);
        assert_eq!(engine_warm.instructions_executed, 6);
        assert_eq!(
            engine_warm
                .result_stack()
                .peek(0)
                .unwrap()
                .as_int()
                .unwrap()
                .to_i128()
                .unwrap(),
            51
        );
    }

    #[test]
    fn compile_register_ir_rejects_out_of_bounds_regs_slots_and_live_stack() {
        let base = || RegisterIrProgram {
            ops: vec![RegOp::Ret],
            live_stack: Vec::new(),
            reg_count: 1,
            neovm_instruction_count: 1,
            has_branches: false,
            min_locals: 0,
            init_locals: 0,
            min_args: 0,
        };

        let mut bad_init_and_min = base();
        bad_init_and_min.init_locals = 1;
        bad_init_and_min.min_locals = 1;
        assert!(matches!(
            compile_register_ir(&bad_init_and_min),
            Err(JitError::Backend(_))
        ));

        let mut bad_reg = base();
        bad_reg.ops = vec![RegOp::LoadConstInt { dst: 1, value: 1 }, RegOp::Ret];
        assert!(matches!(
            compile_register_ir(&bad_reg),
            Err(JitError::Backend(_))
        ));

        let mut bad_local = base();
        bad_local.ops = vec![RegOp::LoadLocal { dst: 0, slot: 0 }, RegOp::Ret];
        assert!(matches!(
            compile_register_ir(&bad_local),
            Err(JitError::Backend(_))
        ));

        let mut bad_arg = base();
        bad_arg.ops = vec![RegOp::StoreArg { slot: 0, src: 0 }, RegOp::Ret];
        assert!(matches!(
            compile_register_ir(&bad_arg),
            Err(JitError::Backend(_))
        ));

        let mut bad_live = base();
        bad_live.live_stack = vec![1];
        assert!(matches!(
            compile_register_ir(&bad_live),
            Err(JitError::Backend(_))
        ));

        let mut bad_imm = base();
        bad_imm.ops = vec![
            RegOp::LoadConstInt {
                dst: 0,
                value: i128::from(i64::MAX) + 1,
            },
            RegOp::Ret,
        ];
        assert_eq!(
            compile_register_ir(&bad_imm).unwrap_err(),
            JitError::ImmediateOutOfRange
        );
    }

    #[test]
    fn jit_tracks_exact_femto_gas_and_falls_back_on_budget_or_slow_opcode() {
        let script = Script::new(
            vec![
                OpCode::PUSH10.byte(),
                OpCode::PUSH7.byte(),
                OpCode::ADD.byte(),
                OpCode::RET.byte(),
            ],
            false,
        )
        .unwrap();
        let ir = RegisterIrProgram::lower(&script).unwrap();
        let compiled = compile_register_ir(&ir).unwrap();

        let mut table = [0u64; 256];
        table[OpCode::PUSH10.byte() as usize] = 11;
        table[OpCode::PUSH7.byte() as usize] = 13;
        table[OpCode::ADD.byte() as usize] = 17;
        table[OpCode::RET.byte() as usize] = 19;

        let mut out = Vec::new();
        let (steps, gas) = compiled
            .execute_into_with_budget_and_gas(&[], &[], 10, &table, 60, &mut out)
            .expect("exact gas budget succeeds");
        assert_eq!(steps, 4);
        assert_eq!(gas, 60);
        assert_eq!(out, vec![RegVal::Int(17)]);

        // One femtoGAS short -> seamless fallback (`None`).
        assert!(
            compiled
                .execute_into_with_budget_and_gas(&[], &[], 10, &table, 59, &mut out)
                .is_none()
        );

        // Slow-opcode sentinel -> seamless fallback (`None`).
        table[OpCode::ADD.byte() as usize] = FAST_GAS_SLOW_OPCODE;
        assert!(
            compiled
                .execute_into_with_budget_and_gas(&[], &[], 10, &table, u64::MAX, &mut out)
                .is_none()
        );
    }

    #[test]
    fn jit_supports_leading_initslot_loops_and_rejects_uninitialized_or_invalid_forms() {
        // Sum 1..=10 using leading `INITSLOT 2, 0` (slot 0 = sum, slot 1 = i).
        // Offsets: 0: INITSLOT(3), 3: PUSH0(1), 4: STLOC0(1), 5: PUSH10(1), 6: STLOC1(1),
        // 7: LDLOC1(1), 8: JMPIFNOT(2)->19, 10: LDLOC0(1), 11: LDLOC1(1), 12: ADD(1),
        // 13: STLOC0(1), 14: LDLOC1(1), 15: DEC(1), 16: STLOC1(1), 17: JMP(2)->7,
        // 19: LDLOC0(1), 20: RET(1).
        let bytes = vec![
            OpCode::INITSLOT.byte(),
            2,
            0,
            OpCode::PUSH0.byte(),
            OpCode::STLOC0.byte(),
            OpCode::PUSH10.byte(),
            OpCode::STLOC1.byte(),
            OpCode::LDLOC1.byte(),
            OpCode::JMPIFNOT.byte(),
            11, // ip=8 -> ip=19 (LDLOC0)
            OpCode::LDLOC0.byte(),
            OpCode::LDLOC1.byte(),
            OpCode::ADD.byte(),
            OpCode::STLOC0.byte(),
            OpCode::LDLOC1.byte(),
            OpCode::DEC.byte(),
            OpCode::STLOC1.byte(),
            OpCode::JMP.byte(),
            (-10i8) as u8, // ip=17 -> ip=7 (LDLOC1)
            OpCode::LDLOC0.byte(),
            OpCode::RET.byte(),
        ];
        let script = Script::new(bytes, false).expect("script");
        let ir = RegisterIrProgram::lower(&script).expect("INITSLOT loop lowers");
        assert_eq!(ir.init_locals, 2);
        assert_eq!(ir.min_locals, 0);
        assert!(ir.has_branches);

        let ir_res = ir.execute(&mut [], &mut []).expect("ir exec");
        let compiled = compile_register_ir(&ir).expect("jit compile");
        let jit_res = compiled.execute(&mut [], &mut []).expect("jit exec");
        assert_eq!(jit_res, ir_res);
        assert_eq!(jit_res.stack, vec![RegVal::Int(55)]);

        let mut engine = ExecutionEngine::new(None);
        engine.load_script(script.clone(), -1, 0).expect("load");
        assert_eq!(engine.execute(), VMState::HALT);
        assert_eq!(
            jit_res.neovm_instruction_count,
            engine.instructions_executed
        );
        assert_eq!(
            engine
                .result_stack()
                .peek(0)
                .unwrap()
                .as_int()
                .unwrap()
                .to_i128()
                .unwrap(),
            55
        );

        // `matches_entry_limits` counts `init_locals + reg_count` against `max_stack_size`.
        let needed = ir.init_locals + ir.reg_count;
        assert!(compiled.matches_entry_limits(100, needed));
        assert!(!compiled.matches_entry_limits(100, needed - 1));

        // Reading a local that is only initialized on one branch must reject (`None`).
        let uninit_branch = Script::new(
            vec![
                OpCode::INITSLOT.byte(),
                1,
                0,
                OpCode::PUSHT.byte(),
                OpCode::JMPIFNOT.byte(),
                4, // ip=4 -> ip=8 (LDLOC0)
                OpCode::PUSH1.byte(),
                OpCode::STLOC0.byte(),
                OpCode::LDLOC0.byte(),
                OpCode::RET.byte(),
            ],
            false,
        )
        .unwrap();
        assert!(RegisterIrProgram::lower(&uninit_branch).is_none());

        // `INITSLOT` with `args > 0`, `locals == 0`, mid-script `INITSLOT`, or
        // back-edge jumping to `INITSLOT` at ip=0 must all reject (`None`).
        let with_args = Script::new(
            vec![OpCode::INITSLOT.byte(), 1, 1, OpCode::RET.byte()],
            false,
        )
        .unwrap();
        assert!(RegisterIrProgram::lower(&with_args).is_none());

        let zero_zero = Script::new(
            vec![OpCode::INITSLOT.byte(), 0, 0, OpCode::RET.byte()],
            false,
        )
        .unwrap();
        assert!(RegisterIrProgram::lower(&zero_zero).is_none());

        let mid_script = Script::new(
            vec![
                OpCode::PUSH0.byte(),
                OpCode::INITSLOT.byte(),
                1,
                0,
                OpCode::RET.byte(),
            ],
            false,
        )
        .unwrap();
        assert!(RegisterIrProgram::lower(&mid_script).is_none());

        let jump_to_init = Script::new(
            vec![
                OpCode::INITSLOT.byte(),
                1,
                0,
                OpCode::JMP.byte(),
                (-3i8) as u8,
            ],
            false,
        )
        .unwrap();
        assert!(RegisterIrProgram::lower(&jump_to_init).is_none());
    }
}
