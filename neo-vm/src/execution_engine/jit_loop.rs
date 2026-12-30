#![allow(unsafe_code)]
//! General-purpose x86-64 W^X native integer loop JIT for NeoVM pure-integer loops.
//!
//! Compiles top-tested, stack-balanced, straight-line pure-integer loops
//! `[loop_start ..= back_edge]` into native x86-64 machine code on strict
//! `RW -> RX` (W^X) executable pages. Every signed 64-bit arithmetic overflow,
//! out-of-range shift, instruction-count limit, or femtoGAS budget boundary
//! exits cleanly with committed pre-iteration locals so the canonical NeoVM
//! interpreter resumes bit-for-bit identically to Neo C# `v3.11.6`.

use crate::OpCode;
use crate::interop_service::{FAST_GAS_SLOW_OPCODE, FastGasPlan};
use crate::script::Script;
use crate::slot::Slot;
use crate::stack_item::{StackItem, VmInteger};
use crate::vm::packed_script::PackedInsn;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

const MAX_JIT_LOCALS: usize = 8;
const MAX_JIT_STACK: usize = 8;
const MAX_CACHED_LOOPS: usize = 64;
const MIN_ITERS_TO_JIT: u64 = 4;
const MAX_LOOP_INSNS: usize = 128;
const JIT_PAGE_SIZE: usize = 4096;

const EXIT_GUARD: u64 = 0;
const EXIT_BUDGET: u64 = 1;
const EXIT_BAILOUT: u64 = 2;

/// Native SysV64 entry signature (uniform on Windows x86-64 MSVC and Unix x86-64):
/// `(locals_ptr: *mut i64, max_iters: u64, max_shift: u64, out_iters: *mut u64) -> status`
type JitLoopFn = unsafe extern "sysv64" fn(*mut i64, u64, u64, *mut u64) -> u64;

/// Strictly W^X executable code buffer (`RW` during emission, flipped to `RX`
/// before first call, freed on `Drop`).
struct ExecutableCode {
    ptr: *mut u8,
    size: usize,
}

// SAFETY: The backing page is immutable (`PAGE_EXECUTE_READ` / `PROT_READ | PROT_EXEC`)
// after construction and contains position-independent pure machine code with no
// mutable global references.
unsafe impl Send for ExecutableCode {}
// SAFETY: The immutable executable page can safely be invoked concurrently from multiple threads.
unsafe impl Sync for ExecutableCode {}

#[cfg(windows)]
mod os_mem {
    use core::ffi::c_void;

    const MEM_COMMIT_RESERVE: u32 = 0x3000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(
            addr: *mut c_void,
            size: usize,
            alloc_type: u32,
            protect: u32,
        ) -> *mut c_void;
        fn VirtualProtect(
            addr: *mut c_void,
            size: usize,
            new_protect: u32,
            old_protect: *mut u32,
        ) -> i32;
        fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn FlushInstructionCache(process: *mut c_void, base: *const c_void, size: usize) -> i32;
    }

    pub(super) fn alloc_rx(code: &[u8]) -> Option<(*mut u8, usize)> {
        if code.is_empty() || code.len() > super::JIT_PAGE_SIZE {
            return None;
        }
        let size = super::JIT_PAGE_SIZE;
        // SAFETY: Standard Win32 W^X sequence: allocate RW, copy code, flip to RX, flush icache.
        unsafe {
            let mem = VirtualAlloc(
                core::ptr::null_mut(),
                size,
                MEM_COMMIT_RESERVE,
                PAGE_READWRITE,
            );
            if mem.is_null() {
                return None;
            }
            core::ptr::copy_nonoverlapping(code.as_ptr(), mem.cast::<u8>(), code.len());
            let mut old_prot = 0u32;
            if VirtualProtect(mem, size, PAGE_EXECUTE_READ, &mut old_prot) == 0 {
                let _ = VirtualFree(mem, 0, MEM_RELEASE);
                return None;
            }
            let _ = FlushInstructionCache(GetCurrentProcess(), mem.cast_const(), code.len());
            Some((mem.cast::<u8>(), size))
        }
    }

    pub(super) unsafe fn free_rx(ptr: *mut u8, _size: usize) {
        // SAFETY: `ptr` was allocated by `VirtualAlloc` with `MEM_RESERVE`.
        unsafe {
            let _ = VirtualFree(ptr.cast::<c_void>(), 0, MEM_RELEASE);
        }
    }
}

#[cfg(unix)]
mod os_mem {
    use core::ffi::c_void;

    const PROT_READ: i32 = 0x1;
    const PROT_WRITE: i32 = 0x2;
    const PROT_EXEC: i32 = 0x4;
    const MAP_PRIVATE: i32 = 0x02;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    const MAP_ANON: i32 = 0x1000;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    const MAP_ANON: i32 = 0x20;
    const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: isize,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, length: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, length: usize) -> i32;
    }

    pub(super) fn alloc_rx(code: &[u8]) -> Option<(*mut u8, usize)> {
        if code.is_empty() || code.len() > super::JIT_PAGE_SIZE {
            return None;
        }
        let size = super::JIT_PAGE_SIZE;
        // SAFETY: Standard POSIX W^X sequence: mmap RW, copy code, mprotect RX.
        unsafe {
            let mem = mmap(
                core::ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANON,
                -1,
                0,
            );
            if mem.is_null() || mem == MAP_FAILED {
                return None;
            }
            core::ptr::copy_nonoverlapping(code.as_ptr(), mem.cast::<u8>(), code.len());
            if mprotect(mem, size, PROT_READ | PROT_EXEC) != 0 {
                let _ = munmap(mem, size);
                return None;
            }
            Some((mem.cast::<u8>(), size))
        }
    }

    pub(super) unsafe fn free_rx(ptr: *mut u8, size: usize) {
        // SAFETY: `ptr` and `size` came directly from `mmap` above.
        unsafe {
            let _ = munmap(ptr.cast::<c_void>(), size);
        }
    }
}

impl ExecutableCode {
    fn from_bytes(code: &[u8]) -> Option<Self> {
        let (ptr, size) = os_mem::alloc_rx(code)?;
        Some(Self { ptr, size })
    }

    #[inline(always)]
    fn entry_fn(&self) -> JitLoopFn {
        // SAFETY: `self.ptr` points to a validated `RX` page emitted with `extern "sysv64"` ABI.
        unsafe { core::mem::transmute::<*mut u8, JitLoopFn>(self.ptr) }
    }
}

impl Drop for ExecutableCode {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.size` were allocated by `os_mem::alloc_rx`.
        unsafe {
            os_mem::free_rx(self.ptr, self.size);
        }
    }
}

pub(crate) struct CompiledLoop {
    code: ExecutableCode,
    exit_target: usize,
    guard_ops: Vec<u8>,
    body_ops: Vec<u8>,
    peak_depth: usize,
    read_mask: u8,
    write_mask: u8,
    max_local_needed: usize,
    min_required_max_shift: u64,
}

impl std::fmt::Debug for CompiledLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledLoop")
            .field("exit_target", &self.exit_target)
            .finish()
    }
}

pub(crate) enum JitAttempt {
    Executed(usize),
    Unjittable,
    SkipOnce,
}

impl CompiledLoop {
    #[inline]
    fn compute_costs(&self, plan: Option<FastGasPlan>) -> Option<(u64, u64)> {
        let Some(p) = plan else {
            return Some((0, 0));
        };
        let mut exit_femto = 0u64;
        for &op in &self.guard_ops {
            let c = p.opcode_femto[op as usize];
            if c == FAST_GAS_SLOW_OPCODE {
                return None;
            }
            exit_femto = exit_femto.checked_add(c)?;
        }
        let mut iter_femto = exit_femto;
        for &op in &self.body_ops {
            let c = p.opcode_femto[op as usize];
            if c == FAST_GAS_SLOW_OPCODE {
                return None;
            }
            iter_femto = iter_femto.checked_add(c)?;
        }
        Some((exit_femto, iter_femto))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    script_sha256: [u8; 32],
    loop_start: u32,
    back_edge: u32,
}

struct JitLoopCache {
    entries: VecDeque<(CacheKey, Option<Arc<CompiledLoop>>)>,
}

impl JitLoopCache {
    fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(MAX_CACHED_LOOPS),
        }
    }

    fn get(&self, key: &CacheKey) -> Option<Option<Arc<CompiledLoop>>> {
        for (k, v) in &self.entries {
            if k == key {
                return Some(v.clone());
            }
        }
        None
    }

    fn insert(&mut self, key: CacheKey, val: Option<Arc<CompiledLoop>>) {
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| *k == key) {
            *existing = val;
            return;
        }
        if self.entries.len() >= MAX_CACHED_LOOPS {
            self.entries.pop_front();
        }
        self.entries.push_back((key, val));
    }
}

fn global_cache() -> &'static Mutex<JitLoopCache> {
    static CACHE: OnceLock<Mutex<JitLoopCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(JitLoopCache::new()))
}

// ============================================================================
// Minimal x86-64 machine code emitter (Intel SDM Volume 2 encodings)
// ============================================================================

const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const RSP: u8 = 4;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;
const R8: u8 = 8;
const R9: u8 = 9;
const R10: u8 = 10;
const R11: u8 = 11;
const R12: u8 = 12;
const R13: u8 = 13;
const R14: u8 = 14;
const R15: u8 = 15;

const LOCAL_REGS: [u8; 4] = [R8, R9, R10, R11];
const VSTACK_REGS: [u8; 4] = [RBP, RDI, RSI, RDX];

#[derive(Clone, Copy)]
enum CondCode {
    O = 0x0,
    Ae = 0x3,
    E = 0x4,
    Ne = 0x5,
    L = 0xC,
    Ge = 0xD,
    Le = 0xE,
    G = 0xF,
}

struct X64Emitter {
    buf: Vec<u8>,
}

impl X64Emitter {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
        }
    }

    #[inline(always)]
    const fn lo(r: u8) -> u8 {
        r & 7
    }

    #[inline(always)]
    const fn hi(r: u8) -> u8 {
        (r >> 3) & 1
    }

    #[inline(always)]
    const fn rex(w: u8, r: u8, x: u8, b: u8) -> u8 {
        0x40 | (w << 3) | (r << 2) | (x << 1) | b
    }

    #[inline(always)]
    const fn modrm(m: u8, reg: u8, rm: u8) -> u8 {
        (m << 6) | ((reg & 7) << 3) | (rm & 7)
    }

    fn pos(&self) -> usize {
        self.buf.len()
    }

    fn push_r64(&mut self, r: u8) {
        if r >= 8 {
            self.buf.push(0x41);
        }
        self.buf.push(0x50 | Self::lo(r));
    }

    fn pop_r64(&mut self, r: u8) {
        if r >= 8 {
            self.buf.push(0x41);
        }
        self.buf.push(0x58 | Self::lo(r));
    }

    fn ret(&mut self) {
        self.buf.push(0xC3);
    }

    fn sub_rsp_imm8(&mut self, imm: u8) {
        self.buf.extend_from_slice(&[0x48, 0x83, 0xEC, imm]);
    }

    fn add_rsp_imm8(&mut self, imm: u8) {
        self.buf.extend_from_slice(&[0x48, 0x83, 0xC4, imm]);
    }

    fn mov_rr(&mut self, dst: u8, src: u8) {
        if dst == src {
            return;
        }
        self.buf.extend_from_slice(&[
            Self::rex(1, Self::hi(src), 0, Self::hi(dst)),
            0x89,
            Self::modrm(3, src, dst),
        ]);
    }

    fn mov_rm_disp8(&mut self, dst: u8, base: u8, disp: i8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, Self::hi(dst), 0, Self::hi(base)),
            0x8B,
            Self::modrm(1, dst, base),
        ]);
        if Self::lo(base) == 4 {
            self.buf.push(0x24);
        }
        self.buf.push(disp as u8);
    }

    fn mov_mr_disp8(&mut self, base: u8, disp: i8, src: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, Self::hi(src), 0, Self::hi(base)),
            0x89,
            Self::modrm(1, src, base),
        ]);
        if Self::lo(base) == 4 {
            self.buf.push(0x24);
        }
        self.buf.push(disp as u8);
    }

    fn mov_ri64(&mut self, dst: u8, imm: i64) {
        if imm == 0 {
            if dst >= 8 {
                self.buf.push(Self::rex(0, Self::hi(dst), 0, Self::hi(dst)));
            }
            self.buf
                .extend_from_slice(&[0x31, Self::modrm(3, dst, dst)]);
        } else if let Ok(imm32) = i32::try_from(imm) {
            self.buf.extend_from_slice(&[
                Self::rex(1, 0, 0, Self::hi(dst)),
                0xC7,
                Self::modrm(3, 0, dst),
            ]);
            self.buf.extend_from_slice(&imm32.to_le_bytes());
        } else {
            self.buf
                .extend_from_slice(&[Self::rex(1, 0, 0, Self::hi(dst)), 0xB8 | Self::lo(dst)]);
            self.buf.extend_from_slice(&imm.to_le_bytes());
        }
    }

    fn alu_rr(&mut self, opcode: u8, dst: u8, src: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, Self::hi(src), 0, Self::hi(dst)),
            opcode,
            Self::modrm(3, src, dst),
        ]);
    }

    fn add_rr(&mut self, dst: u8, src: u8) {
        self.alu_rr(0x01, dst, src);
    }

    fn sub_rr(&mut self, dst: u8, src: u8) {
        self.alu_rr(0x29, dst, src);
    }

    fn and_rr(&mut self, dst: u8, src: u8) {
        self.alu_rr(0x21, dst, src);
    }

    fn or_rr(&mut self, dst: u8, src: u8) {
        self.alu_rr(0x09, dst, src);
    }

    fn xor_rr(&mut self, dst: u8, src: u8) {
        self.alu_rr(0x31, dst, src);
    }

    fn cmp_rr(&mut self, lhs: u8, rhs: u8) {
        self.alu_rr(0x39, lhs, rhs);
    }

    fn imul_rr(&mut self, dst: u8, src: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, Self::hi(dst), 0, Self::hi(src)),
            0x0F,
            0xAF,
            Self::modrm(3, dst, src),
        ]);
    }

    fn alu_ri32(&mut self, ext: u8, dst: u8, imm: i32) {
        if let Ok(imm8) = i8::try_from(imm) {
            self.buf.extend_from_slice(&[
                Self::rex(1, 0, 0, Self::hi(dst)),
                0x83,
                Self::modrm(3, ext, dst),
                imm8 as u8,
            ]);
        } else {
            self.buf.extend_from_slice(&[
                Self::rex(1, 0, 0, Self::hi(dst)),
                0x81,
                Self::modrm(3, ext, dst),
            ]);
            self.buf.extend_from_slice(&imm.to_le_bytes());
        }
    }

    fn add_ri32(&mut self, dst: u8, imm: i32) {
        self.alu_ri32(0, dst, imm);
    }

    fn or_ri32(&mut self, dst: u8, imm: i32) {
        self.alu_ri32(1, dst, imm);
    }

    fn and_ri32(&mut self, dst: u8, imm: i32) {
        self.alu_ri32(4, dst, imm);
    }

    fn sub_ri32(&mut self, dst: u8, imm: i32) {
        self.alu_ri32(5, dst, imm);
    }

    fn xor_ri32(&mut self, dst: u8, imm: i32) {
        self.alu_ri32(6, dst, imm);
    }

    fn cmp_ri32(&mut self, dst: u8, imm: i32) {
        self.alu_ri32(7, dst, imm);
    }

    fn imul_rri32(&mut self, dst: u8, src: u8, imm: i32) {
        if let Ok(imm8) = i8::try_from(imm) {
            self.buf.extend_from_slice(&[
                Self::rex(1, Self::hi(dst), 0, Self::hi(src)),
                0x6B,
                Self::modrm(3, dst, src),
                imm8 as u8,
            ]);
        } else {
            self.buf.extend_from_slice(&[
                Self::rex(1, Self::hi(dst), 0, Self::hi(src)),
                0x69,
                Self::modrm(3, dst, src),
            ]);
            self.buf.extend_from_slice(&imm.to_le_bytes());
        }
    }

    fn neg_r(&mut self, dst: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, 0, 0, Self::hi(dst)),
            0xF7,
            Self::modrm(3, 3, dst),
        ]);
    }

    fn not_r(&mut self, dst: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, 0, 0, Self::hi(dst)),
            0xF7,
            Self::modrm(3, 2, dst),
        ]);
    }

    fn shl_r_cl(&mut self, dst: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, 0, 0, Self::hi(dst)),
            0xD3,
            Self::modrm(3, 4, dst),
        ]);
    }

    fn sar_r_cl(&mut self, dst: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, 0, 0, Self::hi(dst)),
            0xD3,
            Self::modrm(3, 7, dst),
        ]);
    }

    fn shl_ri8(&mut self, dst: u8, shift: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, 0, 0, Self::hi(dst)),
            0xC1,
            Self::modrm(3, 4, dst),
            shift,
        ]);
    }

    fn sar_ri8(&mut self, dst: u8, shift: u8) {
        self.buf.extend_from_slice(&[
            Self::rex(1, 0, 0, Self::hi(dst)),
            0xC1,
            Self::modrm(3, 7, dst),
            shift,
        ]);
    }

    fn jmp_rel32_placeholder(&mut self) -> usize {
        self.buf.push(0xE9);
        let patch_pos = self.buf.len();
        self.buf.extend_from_slice(&[0u8; 4]);
        patch_pos
    }

    fn jmp_rel32_to(&mut self, target: usize) {
        self.buf.push(0xE9);
        let next_ip = self.buf.len() + 4;
        let rel = (target as isize - next_ip as isize) as i32;
        self.buf.extend_from_slice(&rel.to_le_bytes());
    }

    fn jcc_rel32_placeholder(&mut self, cc: CondCode) -> usize {
        self.buf.extend_from_slice(&[0x0F, 0x80 | (cc as u8)]);
        let patch_pos = self.buf.len();
        self.buf.extend_from_slice(&[0u8; 4]);
        patch_pos
    }

    fn patch_rel32(&mut self, patch_pos: usize, target: usize) {
        let next_ip = patch_pos + 4;
        let rel = (target as isize - next_ip as isize) as i32;
        self.buf[patch_pos..patch_pos + 4].copy_from_slice(&rel.to_le_bytes());
    }
}

// ============================================================================
// NeoVM loop IR, validation, and x86-64 code generation
// ============================================================================

#[derive(Clone, Copy)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn invert(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::Lt => Self::Ge,
            Self::Le => Self::Gt,
            Self::Gt => Self::Le,
            Self::Ge => Self::Lt,
        }
    }

    fn to_cc(self) -> CondCode {
        match self {
            Self::Eq => CondCode::E,
            Self::Ne => CondCode::Ne,
            Self::Lt => CondCode::L,
            Self::Le => CondCode::Le,
            Self::Gt => CondCode::G,
            Self::Ge => CondCode::Ge,
        }
    }
}

#[derive(Clone, Copy)]
enum BinOp {
    Add,
    Sub,
    Mul,
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

#[derive(Clone, Copy)]
enum UnOp {
    Inc,
    Dec,
    Neg,
    Not,
}

#[derive(Clone, Copy)]
enum LoopIr {
    PushImm(i64),
    LdLoc(u8),
    StLoc(u8),
    Dup,
    Drop,
    Swap,
    Over,
    Nip,
    Un(UnOp),
    Bin(BinOp),
    GuardCmp(CmpOp),
}

const OP_PUSHINT8: u8 = OpCode::PUSHINT8.byte();
const OP_PUSHINT16: u8 = OpCode::PUSHINT16.byte();
const OP_PUSHINT32: u8 = OpCode::PUSHINT32.byte();
const OP_PUSHINT64: u8 = OpCode::PUSHINT64.byte();
const OP_PUSHM1: u8 = OpCode::PUSHM1.byte();
const OP_PUSH0: u8 = OpCode::PUSH0.byte();
const OP_PUSH16: u8 = OpCode::PUSH16.byte();
const OP_NOP: u8 = OpCode::NOP.byte();
const OP_JMP: u8 = OpCode::JMP.byte();
const OP_JMP_L: u8 = OpCode::JMP_L.byte();
const OP_JMPIF: u8 = OpCode::JMPIF.byte();
const OP_JMPIF_L: u8 = OpCode::JMPIF_L.byte();
const OP_JMPIFNOT: u8 = OpCode::JMPIFNOT.byte();
const OP_JMPIFNOT_L: u8 = OpCode::JMPIFNOT_L.byte();
const OP_JMPEQ: u8 = OpCode::JMPEQ.byte();
const OP_JMPEQ_L: u8 = OpCode::JMPEQ_L.byte();
const OP_JMPNE: u8 = OpCode::JMPNE.byte();
const OP_JMPNE_L: u8 = OpCode::JMPNE_L.byte();
const OP_JMPGT: u8 = OpCode::JMPGT.byte();
const OP_JMPGT_L: u8 = OpCode::JMPGT_L.byte();
const OP_JMPGE: u8 = OpCode::JMPGE.byte();
const OP_JMPGE_L: u8 = OpCode::JMPGE_L.byte();
const OP_JMPLT: u8 = OpCode::JMPLT.byte();
const OP_JMPLT_L: u8 = OpCode::JMPLT_L.byte();
const OP_JMPLE: u8 = OpCode::JMPLE.byte();
const OP_JMPLE_L: u8 = OpCode::JMPLE_L.byte();
const OP_DROP: u8 = OpCode::DROP.byte();
const OP_NIP: u8 = OpCode::NIP.byte();
const OP_DUP: u8 = OpCode::DUP.byte();
const OP_OVER: u8 = OpCode::OVER.byte();
const OP_SWAP: u8 = OpCode::SWAP.byte();
const OP_LDLOC0: u8 = OpCode::LDLOC0.byte();
const OP_LDLOC6: u8 = OpCode::LDLOC6.byte();
const OP_LDLOC: u8 = OpCode::LDLOC.byte();
const OP_STLOC0: u8 = OpCode::STLOC0.byte();
const OP_STLOC6: u8 = OpCode::STLOC6.byte();
const OP_STLOC: u8 = OpCode::STLOC.byte();
const OP_INVERT: u8 = OpCode::INVERT.byte();
const OP_AND: u8 = OpCode::AND.byte();
const OP_OR: u8 = OpCode::OR.byte();
const OP_XOR: u8 = OpCode::XOR.byte();
const OP_NEGATE: u8 = OpCode::NEGATE.byte();
const OP_INC: u8 = OpCode::INC.byte();
const OP_DEC: u8 = OpCode::DEC.byte();
const OP_ADD: u8 = OpCode::ADD.byte();
const OP_SUB: u8 = OpCode::SUB.byte();
const OP_MUL: u8 = OpCode::MUL.byte();
const OP_SHL: u8 = OpCode::SHL.byte();
const OP_SHR: u8 = OpCode::SHR.byte();
const OP_NUMEQUAL: u8 = OpCode::NUMEQUAL.byte();
const OP_NUMNOTEQUAL: u8 = OpCode::NUMNOTEQUAL.byte();
const OP_LT: u8 = OpCode::LT.byte();
const OP_LE: u8 = OpCode::LE.byte();
const OP_GT: u8 = OpCode::GT.byte();
const OP_GE: u8 = OpCode::GE.byte();

fn decode_push_int(insn: PackedInsn, script_bytes: &[u8], ip: usize) -> Option<i64> {
    match insn.opcode {
        OP_PUSHM1 if insn.size == 1 => Some(-1),
        OP_PUSH0..=OP_PUSH16 if insn.size == 1 => Some(i64::from(insn.opcode - OP_PUSH0)),
        OP_PUSHINT8 if insn.size == 2 => Some(i64::from(insn.imm)),
        OP_PUSHINT16 if insn.size == 3 => Some(i64::from(insn.imm)),
        OP_PUSHINT32 if insn.size == 5 => Some(i64::from(insn.imm)),
        OP_PUSHINT64 if insn.size == 9 && ip + 9 <= script_bytes.len() => {
            let bytes = <[u8; 8]>::try_from(&script_bytes[ip + 1..ip + 9]).ok()?;
            Some(i64::from_le_bytes(bytes))
        }
        _ => None,
    }
}

fn compile_loop(
    packed: &[PackedInsn],
    script_bytes: &[u8],
    loop_start: usize,
    back_edge: usize,
) -> Option<CompiledLoop> {
    if loop_start >= back_edge || back_edge >= packed.len() {
        return None;
    }
    let back_insn = packed[back_edge];
    if !matches!(back_insn.opcode, OP_JMP | OP_JMP_L)
        || back_insn.size == 0
        || back_insn.jump_target() != Some(loop_start)
    {
        return None;
    }

    let mut ir = Vec::with_capacity(32);
    let mut guard_ops = Vec::with_capacity(8);
    let mut body_ops = Vec::with_capacity(32);
    let mut exit_target: Option<usize> = None;
    let mut seen_guard = false;
    let mut read_mask = 0u8;
    let mut write_mask = 0u8;
    let mut max_local_needed = 0usize;
    let mut depth = 0usize;
    let mut peak_depth = 0usize;
    let mut insn_count = 0usize;

    let mut ip = loop_start;
    while ip < back_edge {
        insn_count += 1;
        if insn_count > MAX_LOOP_INSNS {
            return None;
        }
        let insn = *packed.get(ip)?;
        let step = usize::from(insn.size);
        if step == 0 || ip + step > back_edge {
            return None;
        }
        let op = insn.opcode;
        let ops_vec = if seen_guard {
            &mut body_ops
        } else {
            &mut guard_ops
        };

        if let Some(imm) = decode_push_int(insn, script_bytes, ip) {
            if depth >= MAX_JIT_STACK {
                return None;
            }
            depth += 1;
            peak_depth = peak_depth.max(depth);
            ops_vec.push(op);
            ir.push(LoopIr::PushImm(imm));
            ip += step;
            continue;
        }

        match op {
            OP_NOP => {
                ops_vec.push(op);
                ip += step;
            }
            OP_LDLOC0..=OP_LDLOC6 | OP_LDLOC => {
                let idx = if op == OP_LDLOC {
                    usize::try_from(insn.imm).ok()?
                } else {
                    usize::from(op - OP_LDLOC0)
                };
                if idx >= MAX_JIT_LOCALS || depth >= MAX_JIT_STACK {
                    return None;
                }
                depth += 1;
                peak_depth = peak_depth.max(depth);
                read_mask |= 1u8 << idx;
                max_local_needed = max_local_needed.max(idx + 1);
                ops_vec.push(op);
                ir.push(LoopIr::LdLoc(idx as u8));
                ip += step;
            }
            OP_STLOC0..=OP_STLOC6 | OP_STLOC => {
                // Keep exit-guard side-effect free so EXIT_GUARD leaves locals untouched.
                if !seen_guard || depth == 0 {
                    return None;
                }
                let idx = if op == OP_STLOC {
                    usize::try_from(insn.imm).ok()?
                } else {
                    usize::from(op - OP_STLOC0)
                };
                if idx >= MAX_JIT_LOCALS {
                    return None;
                }
                depth -= 1;
                write_mask |= 1u8 << idx;
                max_local_needed = max_local_needed.max(idx + 1);
                ops_vec.push(op);
                ir.push(LoopIr::StLoc(idx as u8));
                ip += step;
            }
            OP_DUP => {
                if depth == 0 || depth >= MAX_JIT_STACK {
                    return None;
                }
                depth += 1;
                peak_depth = peak_depth.max(depth);
                ops_vec.push(op);
                ir.push(LoopIr::Dup);
                ip += step;
            }
            OP_DROP => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                ops_vec.push(op);
                ir.push(LoopIr::Drop);
                ip += step;
            }
            OP_SWAP => {
                if depth < 2 {
                    return None;
                }
                ops_vec.push(op);
                ir.push(LoopIr::Swap);
                ip += step;
            }
            OP_OVER => {
                if !(2..MAX_JIT_STACK).contains(&depth) {
                    return None;
                }
                depth += 1;
                peak_depth = peak_depth.max(depth);
                ops_vec.push(op);
                ir.push(LoopIr::Over);
                ip += step;
            }
            OP_NIP => {
                if depth < 2 {
                    return None;
                }
                depth -= 1;
                ops_vec.push(op);
                ir.push(LoopIr::Nip);
                ip += step;
            }
            OP_INC | OP_DEC | OP_NEGATE | OP_INVERT => {
                if depth == 0 {
                    return None;
                }
                let u = match op {
                    OP_INC => UnOp::Inc,
                    OP_DEC => UnOp::Dec,
                    OP_NEGATE => UnOp::Neg,
                    OP_INVERT => UnOp::Not,
                    _ => unreachable!(),
                };
                ops_vec.push(op);
                ir.push(LoopIr::Un(u));
                ip += step;
            }
            OP_ADD | OP_SUB | OP_MUL | OP_AND | OP_OR | OP_XOR | OP_SHL | OP_SHR => {
                if depth < 2 {
                    return None;
                }
                let b = match op {
                    OP_ADD => BinOp::Add,
                    OP_SUB => BinOp::Sub,
                    OP_MUL => BinOp::Mul,
                    OP_AND => BinOp::And,
                    OP_OR => BinOp::Or,
                    OP_XOR => BinOp::Xor,
                    OP_SHL => BinOp::Shl,
                    OP_SHR => BinOp::Shr,
                    _ => unreachable!(),
                };
                depth -= 1;
                ops_vec.push(op);
                ir.push(LoopIr::Bin(b));
                ip += step;
            }
            OP_JMPEQ..=OP_JMPLE_L => {
                if seen_guard || depth != 2 {
                    return None;
                }
                let target = insn.jump_target()?;
                if target >= loop_start && target <= back_edge {
                    return None;
                }
                let cmp = match op {
                    OP_JMPEQ | OP_JMPEQ_L => CmpOp::Eq,
                    OP_JMPNE | OP_JMPNE_L => CmpOp::Ne,
                    OP_JMPGT | OP_JMPGT_L => CmpOp::Gt,
                    OP_JMPGE | OP_JMPGE_L => CmpOp::Ge,
                    OP_JMPLT | OP_JMPLT_L => CmpOp::Lt,
                    OP_JMPLE | OP_JMPLE_L => CmpOp::Le,
                    _ => return None,
                };
                depth = 0;
                guard_ops.push(op);
                ir.push(LoopIr::GuardCmp(cmp));
                exit_target = Some(target);
                seen_guard = true;
                ip += step;
            }
            OP_NUMEQUAL | OP_NUMNOTEQUAL | OP_LT | OP_LE | OP_GT | OP_GE => {
                if seen_guard || depth != 2 || step != 1 {
                    return None;
                }
                let next_ip = ip + step;
                if next_ip >= back_edge {
                    return None;
                }
                let br = *packed.get(next_ip)?;
                let br_step = usize::from(br.size);
                if br_step == 0 || next_ip + br_step > back_edge {
                    return None;
                }
                let jump_when_true = match br.opcode {
                    OP_JMPIF | OP_JMPIF_L => true,
                    OP_JMPIFNOT | OP_JMPIFNOT_L => false,
                    _ => return None,
                };
                let target = br.jump_target()?;
                if target >= loop_start && target <= back_edge {
                    return None;
                }
                let raw_cmp = match op {
                    OP_NUMEQUAL => CmpOp::Eq,
                    OP_NUMNOTEQUAL => CmpOp::Ne,
                    OP_LT => CmpOp::Lt,
                    OP_LE => CmpOp::Le,
                    OP_GT => CmpOp::Gt,
                    OP_GE => CmpOp::Ge,
                    _ => unreachable!(),
                };
                let cmp = if jump_when_true {
                    raw_cmp
                } else {
                    raw_cmp.invert()
                };
                depth = 0;
                guard_ops.push(op);
                guard_ops.push(br.opcode);
                ir.push(LoopIr::GuardCmp(cmp));
                exit_target = Some(target);
                seen_guard = true;
                ip = next_ip + br_step;
            }
            _ => return None,
        }
    }

    if ip != back_edge || !seen_guard || depth != 0 || write_mask == 0 {
        return None;
    }
    let exit_target = exit_target?;
    body_ops.push(back_insn.opcode);

    // Emit native x86-64 code.
    let (code_bytes, min_required_max_shift) = emit_x64(&ir, read_mask, write_mask)?;
    let code = ExecutableCode::from_bytes(&code_bytes)?;

    Some(CompiledLoop {
        code,
        exit_target,
        guard_ops,
        body_ops,
        peak_depth,
        read_mask,
        write_mask,
        max_local_needed,
        min_required_max_shift,
    })
}

#[inline]
fn vslot_disp(slot: usize) -> i8 {
    debug_assert!((4..MAX_JIT_STACK).contains(&slot));
    (32 + (slot - 4) * 8) as i8
}

#[inline]
fn spilled_local_disp(idx: usize) -> i8 {
    debug_assert!((4..MAX_JIT_LOCALS).contains(&idx));
    ((idx - 4) * 8) as i8
}

fn load_vslot(em: &mut X64Emitter, slot: usize, scratch: u8) -> u8 {
    if slot < 4 {
        VSTACK_REGS[slot]
    } else {
        em.mov_rm_disp8(scratch, RSP, vslot_disp(slot));
        scratch
    }
}

fn store_vslot(em: &mut X64Emitter, slot: usize, src: u8) {
    if slot < 4 {
        em.mov_rr(VSTACK_REGS[slot], src);
    } else {
        em.mov_mr_disp8(RSP, vslot_disp(slot), src);
    }
}

fn emit_x64(ir: &[LoopIr], read_mask: u8, write_mask: u8) -> Option<(Vec<u8>, u64)> {
    let mut em = X64Emitter::new();
    let mut bailout_patches: Vec<usize> = Vec::new();
    let mut guard_patch: Option<usize> = None;
    let mut min_required_max_shift = 0u64;

    // Prologue: save SysV64 callee-saved registers & reserve 72 bytes of stack scratch:
    //   [rsp +  0..32]: working copies of loc4..loc7
    //   [rsp + 32..64]: spilled vstack[4..8]
    em.push_r64(RBX);
    em.push_r64(RBP);
    em.push_r64(R12);
    em.push_r64(R13);
    em.push_r64(R14);
    em.push_r64(R15);
    em.sub_rsp_imm8(72);

    // Move SysV64 args into fixed loop-control registers.
    em.mov_rr(R12, RDI); // locals_ptr
    em.mov_rr(R13, RSI); // max_iters
    em.mov_rr(RBX, RDX); // max_shift
    em.mov_rr(R15, RCX); // out_iters_ptr
    em.mov_ri64(R14, 0); // completed_iters = 0

    // Load referenced locals into register / stack working copies.
    let used_mask = read_mask | write_mask;
    for idx in 0..MAX_JIT_LOCALS {
        if (used_mask & (1u8 << idx)) != 0 {
            let disp = (idx * 8) as i8;
            if let Some(&reg) = LOCAL_REGS.get(idx) {
                em.mov_rm_disp8(reg, R12, disp);
            } else {
                em.mov_rm_disp8(RAX, R12, disp);
                em.mov_mr_disp8(RSP, spilled_local_disp(idx), RAX);
            }
        }
    }

    // Loop header: check completed_iters >= max_iters (unsigned).
    let loop_header = em.pos();
    em.cmp_rr(R14, R13);
    let budget_patch = em.jcc_rel32_placeholder(CondCode::Ae);

    let mut depth = 0usize;
    let mut pc = 0usize;
    while pc < ir.len() {
        // Peephole 1: `LdLoc(l) + PushImm(imm32) + GuardCmp(cc)` -> single `cmp reg, imm32; jcc`
        if depth == 0
            && pc + 2 < ir.len()
            && let LoopIr::LdLoc(l) = ir[pc]
            && let LoopIr::PushImm(imm) = ir[pc + 1]
            && let LoopIr::GuardCmp(cmp) = ir[pc + 2]
            && let Ok(imm32) = i32::try_from(imm)
        {
            let l_idx = l as usize;
            let lhs_reg = if l_idx < 4 {
                LOCAL_REGS[l_idx]
            } else {
                em.mov_rm_disp8(RAX, RSP, spilled_local_disp(l_idx));
                RAX
            };
            em.cmp_ri32(lhs_reg, imm32);
            guard_patch = Some(em.jcc_rel32_placeholder(cmp.to_cc()));
            pc += 3;
            continue;
        }

        // Peephole 2: `LdLoc(l) + Un(Inc|Dec) + StLoc(l)` -> in-place `add/sub loc, 1; jo`
        if pc + 2 < ir.len()
            && let LoopIr::LdLoc(l1) = ir[pc]
            && let LoopIr::Un(uop @ (UnOp::Inc | UnOp::Dec)) = ir[pc + 1]
            && let LoopIr::StLoc(l2) = ir[pc + 2]
            && l1 == l2
            && (l1 as usize) < 4
        {
            let r = LOCAL_REGS[l1 as usize];
            match uop {
                UnOp::Inc => em.add_ri32(r, 1),
                UnOp::Dec => em.sub_ri32(r, 1),
                _ => unreachable!(),
            }
            bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
            pc += 3;
            continue;
        }

        // Peephole 3: `LdLoc(l) + PushImm(imm32) + Bin(Mul)` -> 3-op `imul dst, loc, imm32; jo`
        if pc + 2 < ir.len()
            && let LoopIr::LdLoc(l) = ir[pc]
            && let LoopIr::PushImm(imm) = ir[pc + 1]
            && let LoopIr::Bin(BinOp::Mul) = ir[pc + 2]
            && (l as usize) < 4
            && depth < 4
            && let Ok(imm32) = i32::try_from(imm)
        {
            let dst = VSTACK_REGS[depth];
            em.imul_rri32(dst, LOCAL_REGS[l as usize], imm32);
            bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
            depth += 1;
            pc += 3;
            continue;
        }

        // Peephole 4: `PushImm(imm32) + Bin(Add|Sub|Mul|And|Or|Xor|Shl|Shr)` on stack top
        if pc + 1 < ir.len()
            && depth >= 1
            && let LoopIr::PushImm(imm) = ir[pc]
            && let LoopIr::Bin(bop) = ir[pc + 1]
        {
            let top_slot = depth - 1;
            match bop {
                BinOp::Add | BinOp::Sub | BinOp::And | BinOp::Or | BinOp::Xor => {
                    if let Ok(imm32) = i32::try_from(imm) {
                        let r = load_vslot(&mut em, top_slot, RAX);
                        match bop {
                            BinOp::Add => {
                                em.add_ri32(r, imm32);
                                bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                            }
                            BinOp::Sub => {
                                em.sub_ri32(r, imm32);
                                bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                            }
                            BinOp::And => em.and_ri32(r, imm32),
                            BinOp::Or => em.or_ri32(r, imm32),
                            BinOp::Xor => em.xor_ri32(r, imm32),
                            _ => unreachable!(),
                        }
                        if top_slot >= 4 {
                            store_vslot(&mut em, top_slot, r);
                        }
                        pc += 2;
                        continue;
                    }
                }
                BinOp::Mul => {
                    if let Ok(imm32) = i32::try_from(imm) {
                        let r = load_vslot(&mut em, top_slot, RAX);
                        em.imul_rri32(r, r, imm32);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                        if top_slot >= 4 {
                            store_vslot(&mut em, top_slot, r);
                        }
                        pc += 2;
                        continue;
                    }
                }
                BinOp::Shr if (1..=63).contains(&imm) => {
                    min_required_max_shift = min_required_max_shift.max(imm as u64);
                    let r = load_vslot(&mut em, top_slot, RAX);
                    em.sar_ri8(r, imm as u8);
                    if top_slot >= 4 {
                        store_vslot(&mut em, top_slot, r);
                    }
                    pc += 2;
                    continue;
                }
                BinOp::Shl if top_slot < 4 && (1..=63).contains(&imm) => {
                    min_required_max_shift = min_required_max_shift.max(imm as u64);
                    let r = load_vslot(&mut em, top_slot, RAX);
                    let shift = imm as u8;
                    em.mov_rr(RCX, r);
                    em.shl_ri8(RCX, shift);
                    em.mov_rr(RAX, RCX);
                    em.sar_ri8(RAX, shift);
                    em.cmp_rr(RAX, r);
                    bailout_patches.push(em.jcc_rel32_placeholder(CondCode::Ne));
                    store_vslot(&mut em, top_slot, RCX);
                    pc += 2;
                    continue;
                }
                _ => {}
            }
        }

        // Peephole 5: `LdLoc(l) + Bin(Add|Sub|Mul|And|Or|Xor)` directly onto stack top
        if pc + 1 < ir.len()
            && depth >= 1
            && let LoopIr::LdLoc(l) = ir[pc]
            && (l as usize) < 4
            && let LoopIr::Bin(
                bop @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::And | BinOp::Or | BinOp::Xor),
            ) = ir[pc + 1]
        {
            let top_slot = depth - 1;
            let dst = load_vslot(&mut em, top_slot, RAX);
            let src = LOCAL_REGS[l as usize];
            match bop {
                BinOp::Add => {
                    em.add_rr(dst, src);
                    bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                }
                BinOp::Sub => {
                    em.sub_rr(dst, src);
                    bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                }
                BinOp::Mul => {
                    em.imul_rr(dst, src);
                    bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                }
                BinOp::And => em.and_rr(dst, src),
                BinOp::Or => em.or_rr(dst, src),
                BinOp::Xor => em.xor_rr(dst, src),
                _ => unreachable!(),
            }
            if top_slot >= 4 {
                store_vslot(&mut em, top_slot, dst);
            }
            pc += 2;
            continue;
        }

        match ir[pc] {
            LoopIr::PushImm(imm) => {
                if depth < 4 {
                    em.mov_ri64(VSTACK_REGS[depth], imm);
                } else {
                    em.mov_ri64(RAX, imm);
                    store_vslot(&mut em, depth, RAX);
                }
                depth += 1;
            }
            LoopIr::LdLoc(l) => {
                let idx = l as usize;
                if idx < 4 {
                    store_vslot(&mut em, depth, LOCAL_REGS[idx]);
                } else {
                    em.mov_rm_disp8(RAX, RSP, spilled_local_disp(idx));
                    store_vslot(&mut em, depth, RAX);
                }
                depth += 1;
            }
            LoopIr::StLoc(l) => {
                depth -= 1;
                let idx = l as usize;
                let src = load_vslot(&mut em, depth, RAX);
                if idx < 4 {
                    em.mov_rr(LOCAL_REGS[idx], src);
                } else {
                    em.mov_mr_disp8(RSP, spilled_local_disp(idx), src);
                }
            }
            LoopIr::Dup => {
                let src = load_vslot(&mut em, depth - 1, RAX);
                store_vslot(&mut em, depth, src);
                depth += 1;
            }
            LoopIr::Drop => {
                depth -= 1;
            }
            LoopIr::Swap => {
                let a = depth - 2;
                let b = depth - 1;
                let ra = load_vslot(&mut em, a, RAX);
                em.mov_rr(RCX, ra);
                let rb = load_vslot(&mut em, b, RAX);
                store_vslot(&mut em, a, rb);
                store_vslot(&mut em, b, RCX);
            }
            LoopIr::Over => {
                let src = load_vslot(&mut em, depth - 2, RAX);
                store_vslot(&mut em, depth, src);
                depth += 1;
            }
            LoopIr::Nip => {
                let top = load_vslot(&mut em, depth - 1, RAX);
                store_vslot(&mut em, depth - 2, top);
                depth -= 1;
            }
            LoopIr::Un(uop) => {
                let slot = depth - 1;
                let r = load_vslot(&mut em, slot, RAX);
                match uop {
                    UnOp::Inc => {
                        em.add_ri32(r, 1);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                    }
                    UnOp::Dec => {
                        em.sub_ri32(r, 1);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                    }
                    UnOp::Neg => {
                        em.neg_r(r);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                    }
                    UnOp::Not => {
                        em.not_r(r);
                    }
                }
                if slot >= 4 {
                    store_vslot(&mut em, slot, r);
                }
            }
            LoopIr::Bin(bop) => {
                let slot_a = depth - 2;
                let slot_b = depth - 1;
                depth -= 1;
                match bop {
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::And | BinOp::Or | BinOp::Xor => {
                        let ra = load_vslot(&mut em, slot_a, RAX);
                        let rb = load_vslot(&mut em, slot_b, RCX);
                        match bop {
                            BinOp::Add => {
                                em.add_rr(ra, rb);
                                bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                            }
                            BinOp::Sub => {
                                em.sub_rr(ra, rb);
                                bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                            }
                            BinOp::Mul => {
                                em.imul_rr(ra, rb);
                                bailout_patches.push(em.jcc_rel32_placeholder(CondCode::O));
                            }
                            BinOp::And => em.and_rr(ra, rb),
                            BinOp::Or => em.or_rr(ra, rb),
                            BinOp::Xor => em.xor_rr(ra, rb),
                            _ => unreachable!(),
                        }
                        if slot_a >= 4 {
                            store_vslot(&mut em, slot_a, ra);
                        }
                    }
                    BinOp::Shr => {
                        let rb = load_vslot(&mut em, slot_b, RCX);
                        em.mov_rr(RCX, rb);
                        em.cmp_ri32(RCX, 1);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::L));
                        em.cmp_ri32(RCX, 63);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::G));
                        em.cmp_rr(RCX, RBX);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::G));
                        let ra = load_vslot(&mut em, slot_a, RAX);
                        em.sar_r_cl(ra);
                        if slot_a >= 4 {
                            store_vslot(&mut em, slot_a, ra);
                        }
                    }
                    BinOp::Shl => {
                        // Dynamic SHL uses `slot_b` (now dead) as temporary to avoid clobbering `RAX`/`RCX`.
                        if slot_a >= 4 || slot_b >= 4 {
                            return None;
                        }
                        let ra = VSTACK_REGS[slot_a];
                        let rb = VSTACK_REGS[slot_b];
                        em.mov_rr(RCX, rb);
                        em.cmp_ri32(RCX, 1);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::L));
                        em.cmp_ri32(RCX, 63);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::G));
                        em.cmp_rr(RCX, RBX);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::G));
                        em.mov_rr(RAX, ra);
                        em.shl_r_cl(RAX);
                        em.mov_rr(rb, RAX);
                        em.sar_r_cl(rb);
                        em.cmp_rr(rb, ra);
                        bailout_patches.push(em.jcc_rel32_placeholder(CondCode::Ne));
                        em.mov_rr(ra, RAX);
                    }
                }
            }
            LoopIr::GuardCmp(cmp) => {
                let ra = load_vslot(&mut em, depth - 2, RAX);
                let rb = load_vslot(&mut em, depth - 1, RCX);
                depth -= 2;
                em.cmp_rr(ra, rb);
                guard_patch = Some(em.jcc_rel32_placeholder(cmp.to_cc()));
            }
        }
        pc += 1;
    }

    let guard_patch = guard_patch?;

    // Commit dirty working locals to `[r12]` ONLY after every fallible instruction
    // in the iteration has succeeded, guaranteeing exact rollback on bailout.
    for idx in 0..MAX_JIT_LOCALS {
        if (write_mask & (1u8 << idx)) != 0 {
            let disp = (idx * 8) as i8;
            if let Some(&reg) = LOCAL_REGS.get(idx) {
                em.mov_mr_disp8(R12, disp, reg);
            } else {
                em.mov_rm_disp8(RAX, RSP, spilled_local_disp(idx));
                em.mov_mr_disp8(R12, disp, RAX);
            }
        }
    }
    em.add_ri32(R14, 1);
    em.jmp_rel32_to(loop_header);

    // Epilogue exit labels.
    let label_guard = em.pos();
    em.mov_ri64(RAX, EXIT_GUARD as i64);
    let epilogue_from_guard = em.jmp_rel32_placeholder();

    let label_budget = em.pos();
    em.mov_ri64(RAX, EXIT_BUDGET as i64);
    let epilogue_from_budget = em.jmp_rel32_placeholder();

    let label_bailout = em.pos();
    em.mov_ri64(RAX, EXIT_BAILOUT as i64);

    let label_epilogue = em.pos();
    em.mov_mr_disp8(R15, 0, R14); // *out_iters = completed_iters
    em.add_rsp_imm8(72);
    em.pop_r64(R15);
    em.pop_r64(R14);
    em.pop_r64(R13);
    em.pop_r64(R12);
    em.pop_r64(RBP);
    em.pop_r64(RBX);
    em.ret();

    em.patch_rel32(guard_patch, label_guard);
    em.patch_rel32(budget_patch, label_budget);
    for patch in bailout_patches {
        em.patch_rel32(patch, label_bailout);
    }
    em.patch_rel32(epilogue_from_guard, label_epilogue);
    em.patch_rel32(epilogue_from_budget, label_epilogue);

    if em.buf.len() > JIT_PAGE_SIZE {
        return None;
    }
    Some((em.buf, min_required_max_shift))
}

#[inline(always)]
const fn is_trivial_drop(item: &StackItem) -> bool {
    match item {
        StackItem::Null | StackItem::Boolean(_) => true,
        StackItem::Integer(i) => i.is_inline(),
        _ => false,
    }
}

/// Attempts to execute the pure-integer loop `[loop_start ..= back_edge]` natively.
///
/// Returns `Some(next_ip)` when at least one iteration or the final exit guard
/// executed natively (having already updated `locals`, `executed`, and `spent_femto`),
/// or `None` to continue on the interpreter fast loop without side effects.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_execute_jit_loop(
    script: &Script,
    packed: &[PackedInsn],
    script_bytes: &[u8],
    loop_start: usize,
    back_edge: usize,
    locals: &mut Option<Slot>,
    plan: Option<FastGasPlan>,
    max_instructions: u64,
    executed: &mut u64,
    spent_femto: &mut u64,
    ref_count: isize,
    max_stack: isize,
    max_shift: i64,
) -> JitAttempt {
    let Some(slot) = locals.as_mut() else {
        return JitAttempt::SkipOnce;
    };
    let slice = slot.items_mut();
    if slice.is_empty() || max_shift < 0 {
        return JitAttempt::SkipOnce;
    }
    let remaining_insns = max_instructions.saturating_sub(*executed);
    if remaining_insns < MIN_ITERS_TO_JIT * 4 {
        return JitAttempt::SkipOnce;
    }

    let (Ok(start_u32), Ok(back_u32)) = (u32::try_from(loop_start), u32::try_from(back_edge))
    else {
        return JitAttempt::Unjittable;
    };

    // Fast path: check per-script cache before computing SHA-256 or taking the global mutex.
    let compiled: Arc<CompiledLoop> = match script.jit_loop_lookup(start_u32, back_u32) {
        Some(Some(c)) => c,
        Some(None) => return JitAttempt::Unjittable,
        None => {
            let built = compile_loop(packed, script_bytes, loop_start, back_edge).map(Arc::new);
            let Some(compiled_new) = built else {
                script.jit_loop_insert(start_u32, back_u32, None);
                return JitAttempt::Unjittable;
            };
            let key = CacheKey {
                script_sha256: script.sha256(),
                loop_start: start_u32,
                back_edge: back_u32,
            };
            let deduped = {
                let mut cache = global_cache().lock();
                if let Some(Some(existing)) = cache.get(&key) {
                    existing
                } else {
                    cache.insert(key, Some(Arc::clone(&compiled_new)));
                    compiled_new
                }
            };
            script.jit_loop_insert(start_u32, back_u32, Some(Arc::clone(&deduped)));
            deduped
        }
    };

    if compiled.max_local_needed > slice.len()
        || ref_count + (compiled.peak_depth as isize) > max_stack
        || (max_shift as u64) < compiled.min_required_max_shift
    {
        return JitAttempt::SkipOnce;
    }

    let Some((exit_femto, iter_femto)) = compiled.compute_costs(plan) else {
        return JitAttempt::SkipOnce;
    };
    let exit_insns = compiled.guard_ops.len() as u64;
    let iter_insns = exit_insns + (compiled.body_ops.len() as u64);
    let max_by_insns = remaining_insns / iter_insns;
    let remaining_budget = match plan {
        Some(p) => p.budget_femto.saturating_sub(*spent_femto),
        None => u64::MAX,
    };
    let max_by_gas = remaining_budget.checked_div(iter_femto).unwrap_or(u64::MAX);
    let max_iters = max_by_insns.min(max_by_gas);
    if max_iters == 0 {
        return JitAttempt::SkipOnce;
    }

    // Snapshot locals into stack-allocated `[i64; 8]` after validating types and drop triviality.
    let mut local_vals = [0i64; MAX_JIT_LOCALS];
    let used_mask = compiled.read_mask | compiled.write_mask;
    for idx in 0..compiled.max_local_needed {
        let bit = 1u8 << idx;
        if (used_mask & bit) != 0 {
            let item = &slice[idx];
            if (compiled.write_mask & bit) != 0 && !is_trivial_drop(item) {
                return JitAttempt::SkipOnce;
            }
            if (compiled.read_mask & bit) != 0 {
                let StackItem::Integer(int) = item else {
                    return JitAttempt::SkipOnce;
                };
                let Some(val) = int.to_i64() else {
                    return JitAttempt::SkipOnce;
                };
                local_vals[idx] = val;
            }
        }
    }

    let mut completed_iters = 0u64;
    let entry = compiled.code.entry_fn();
    // SAFETY: `local_vals` has 8 valid `i64` elements (`MAX_JIT_LOCALS`), `completed_iters`
    // is a valid mutable `u64`, and `entry` is a validated SysV64 W^X native function that
    // accesses only `local_vals[0..max_local_needed]` and `completed_iters`.
    let status = unsafe {
        entry(
            local_vals.as_mut_ptr(),
            max_iters,
            max_shift as u64,
            &mut completed_iters,
        )
    };

    if completed_iters > 0 {
        #[cfg(test)]
        tests::NATIVE_ITERATIONS.set(tests::NATIVE_ITERATIONS.get() + completed_iters);
        for idx in 0..compiled.max_local_needed {
            if (compiled.write_mask & (1u8 << idx)) != 0 {
                // SAFETY: Every written slot was verified `is_trivial_drop` before calling JIT.
                unsafe {
                    core::ptr::write(
                        &mut slice[idx],
                        StackItem::Integer(VmInteger::small(local_vals[idx])),
                    );
                }
            }
        }
        *executed += completed_iters * iter_insns;
        *spent_femto += completed_iters * iter_femto;
    }

    match status {
        EXIT_GUARD => {
            *executed += exit_insns;
            *spent_femto += exit_femto;
            JitAttempt::Executed(compiled.exit_target)
        }
        EXIT_BUDGET | EXIT_BAILOUT if completed_iters > 0 => JitAttempt::Executed(loop_start),
        _ => JitAttempt::SkipOnce,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::{ExecutionEngine, VMState};
    use crate::{ExecutionEngineLimits, ReferenceCounter, ScriptBuilder};

    // Count completed iterations on this test thread. A successful compile
    // alone does not prove the VM executed the native path.
    std::thread_local! {
        pub(super) static NATIVE_ITERATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    fn run_step_by_step(
        script: Script,
        limits: ExecutionEngineLimits,
    ) -> (VMState, Vec<StackItem>, u64) {
        let mut engine = ExecutionEngine::new_with_limits(None, ReferenceCounter::new(), limits);
        engine.load_script(script, 1, 0).expect("load");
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

    fn assert_jit_parity(bytes: Vec<u8>, limits: ExecutionEngineLimits) -> u64 {
        let script = Script::new(bytes, true).expect("valid script");
        let mut fast = ExecutionEngine::new_with_limits(None, ReferenceCounter::new(), limits);
        fast.load_script(script.clone(), 1, 0).expect("load");
        NATIVE_ITERATIONS.set(0);
        let fast_state = fast.execute();
        let iterations = NATIVE_ITERATIONS.replace(0);
        let fast_stack: Vec<StackItem> = fast.result_stack().iter().cloned().collect();
        let fast_insns = fast.instructions_executed;

        let (step_state, step_stack, step_insns) = run_step_by_step(script, limits);
        assert_eq!(NATIVE_ITERATIONS.get(), 0, "reference must single-step");
        assert_eq!(fast_state, step_state, "vm state mismatch");
        assert_eq!(fast_stack, step_stack, "stack mismatch");
        assert_eq!(fast_insns, step_insns, "instructions_executed mismatch");
        iterations
    }

    fn build_bm1_script(iters: i64) -> Vec<u8> {
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        sb.emit_push_int(0);
        sb.emit_opcode(OpCode::STLOC0);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::STLOC1);
        let loop_ip = sb.len() as i32;
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_push_int(iters);
        let jge_ip = sb.len();
        sb.emit_instruction(OpCode::JMPGE_L, &[0, 0, 0, 0]);
        sb.emit_opcode(OpCode::LDLOC1);
        sb.emit_push_int(31);
        sb.emit_opcode(OpCode::MUL);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::SHR);
        sb.emit_opcode(OpCode::XOR);
        sb.emit_push_int(0x7FFF_FFFF);
        sb.emit_opcode(OpCode::AND);
        sb.emit_opcode(OpCode::STLOC1);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::INC);
        sb.emit_opcode(OpCode::STLOC0);
        let back_ip = sb.len() as i32;
        sb.emit_jump(OpCode::JMP_L, loop_ip - back_ip).unwrap();
        let exit_ip = sb.len() as i32;
        let mut bytes = sb.to_array();
        bytes[jge_ip + 1..jge_ip + 5].copy_from_slice(&(exit_ip - jge_ip as i32).to_le_bytes());
        bytes.push(OpCode::LDLOC1.byte());
        bytes.push(OpCode::RET.byte());
        bytes
    }

    #[test]
    fn jit_bm1_loop_matches_canonical_across_limits() {
        let bytes = build_bm1_script(500);
        let iterations = assert_jit_parity(bytes.clone(), ExecutionEngineLimits::default());
        // The first back edge triggers compilation. Environments that disable
        // executable mappings must still run all parity assertions below.
        if ExecutableCode::from_bytes(&[0xc3]).is_some() {
            assert_eq!(iterations, 499);
        }

        // Tight instruction budgets stopping mid-iteration and at exact boundaries.
        for max_insns in [1, 10, 24, 25, 26, 40, 43, 44, 45, 100, 500] {
            assert_jit_parity(
                bytes.clone(),
                ExecutionEngineLimits {
                    max_instructions: max_insns,
                    ..Default::default()
                },
            );
        }

        // Tight stack limits (peak stack is 3 inside the loop body).
        for max_stack in [1, 2, 3, 4, 5] {
            assert_jit_parity(
                bytes.clone(),
                ExecutionEngineLimits {
                    max_stack_size: max_stack,
                    ..Default::default()
                },
            );
        }
    }

    #[test]
    fn jit_overflow_bailouts_preserve_exact_pre_iteration_state() {
        // The first iteration runs before the first back edge. Four more reach
        // i64::MAX, then the overflowing addition must resume in the interpreter.
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        sb.emit_push_int(0);
        sb.emit_opcode(OpCode::STLOC0);
        sb.emit_push_int(i64::MAX - 5);
        sb.emit_opcode(OpCode::STLOC1);
        let loop_ip = sb.len() as i32;
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_push_int(12);
        let jge_ip = sb.len();
        sb.emit_instruction(OpCode::JMPGE_L, &[0, 0, 0, 0]);
        sb.emit_opcode(OpCode::LDLOC1);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_opcode(OpCode::STLOC1);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::INC);
        sb.emit_opcode(OpCode::STLOC0);
        let back_ip = sb.len() as i32;
        sb.emit_jump(OpCode::JMP_L, loop_ip - back_ip).unwrap();
        let exit_ip = sb.len() as i32;
        let mut bytes = sb.to_array();
        bytes[jge_ip + 1..jge_ip + 5].copy_from_slice(&(exit_ip - jge_ip as i32).to_le_bytes());
        bytes.push(OpCode::LDLOC1.byte());
        bytes.push(OpCode::RET.byte());

        let iterations = assert_jit_parity(bytes, ExecutionEngineLimits::default());
        if ExecutableCode::from_bytes(&[0xc3]).is_some() {
            assert_eq!(iterations, 4);
        }
    }

    #[test]
    fn jit_spilled_locals_and_deep_stack_ops_match_canonical() {
        // Exercises loc4..loc6, LT+JMPIFNOT guard, DUP, SWAP, OVER, NIP, SUB, OR, INVERT, SHL, SHR.
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSLOT, &[7, 0]);
        for i in 0..7u8 {
            sb.emit_push_int(i64::from(i) + 1);
            sb.emit_instruction(OpCode::STLOC, &[i]);
        }
        sb.emit_push_int(0);
        sb.emit_instruction(OpCode::STLOC, &[5]); // i = 0 in spilled loc5

        let loop_ip = sb.len() as i32;
        sb.emit_instruction(OpCode::LDLOC, &[5]);
        sb.emit_push_int(40);
        sb.emit_opcode(OpCode::LT);
        let jifnot_ip = sb.len();
        sb.emit_instruction(OpCode::JMPIFNOT_L, &[0, 0, 0, 0]);

        // Deep stack depth 6 + SWAP/OVER/NIP/SHL/SHR/SUB/OR/INVERT/NEGATE
        sb.emit_instruction(OpCode::LDLOC, &[4]);
        sb.emit_instruction(OpCode::LDLOC, &[6]);
        sb.emit_opcode(OpCode::DUP);
        sb.emit_opcode(OpCode::OVER);
        sb.emit_opcode(OpCode::SWAP);
        sb.emit_opcode(OpCode::ADD);
        sb.emit_opcode(OpCode::NIP);
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::SHL);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::SHR);
        sb.emit_opcode(OpCode::INVERT);
        sb.emit_opcode(OpCode::NEGATE);
        sb.emit_push_int(0xFFFF);
        sb.emit_opcode(OpCode::AND);
        sb.emit_opcode(OpCode::SUB);
        sb.emit_push_int(3);
        sb.emit_opcode(OpCode::OR);
        sb.emit_instruction(OpCode::STLOC, &[4]);

        sb.emit_instruction(OpCode::LDLOC, &[5]);
        sb.emit_opcode(OpCode::INC);
        sb.emit_instruction(OpCode::STLOC, &[5]);

        let back_ip = sb.len() as i32;
        sb.emit_jump(OpCode::JMP_L, loop_ip - back_ip).unwrap();
        let exit_ip = sb.len() as i32;
        let mut bytes = sb.to_array();
        bytes[jifnot_ip + 1..jifnot_ip + 5]
            .copy_from_slice(&(exit_ip - jifnot_ip as i32).to_le_bytes());
        bytes.push(OpCode::LDLOC.byte());
        bytes.push(4);
        bytes.push(OpCode::RET.byte());

        assert_jit_parity(bytes, ExecutionEngineLimits::default());
    }

    #[test]
    fn jit_dynamic_shift_overflow_and_negative_shift_bail_out_identically() {
        // Dynamic SHL that overflows i64 mid-loop.
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSLOT, &[3, 0]);
        sb.emit_push_int(0);
        sb.emit_opcode(OpCode::STLOC0);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::STLOC1);
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::STLOC2);
        let loop_ip = sb.len() as i32;
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_push_int(20);
        let jge_ip = sb.len();
        sb.emit_instruction(OpCode::JMPGE_L, &[0, 0, 0, 0]);
        sb.emit_opcode(OpCode::LDLOC1);
        sb.emit_opcode(OpCode::LDLOC2);
        sb.emit_opcode(OpCode::SHL);
        sb.emit_opcode(OpCode::STLOC1);
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_opcode(OpCode::INC);
        sb.emit_opcode(OpCode::STLOC0);
        let back_ip = sb.len() as i32;
        sb.emit_jump(OpCode::JMP_L, loop_ip - back_ip).unwrap();
        let exit_ip = sb.len() as i32;
        let mut bytes = sb.to_array();
        bytes[jge_ip + 1..jge_ip + 5].copy_from_slice(&(exit_ip - jge_ip as i32).to_le_bytes());
        bytes.push(OpCode::LDLOC1.byte());
        bytes.push(OpCode::RET.byte());

        assert_jit_parity(bytes, ExecutionEngineLimits::default());

        // Negative shift faults identically on canonical path.
        let mut neg = ScriptBuilder::new();
        neg.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        neg.emit_push_int(0);
        neg.emit_opcode(OpCode::STLOC0);
        neg.emit_push_int(-1);
        neg.emit_opcode(OpCode::STLOC1);
        let loop_ip = neg.len() as i32;
        neg.emit_opcode(OpCode::LDLOC0);
        neg.emit_push_int(10);
        let jge_ip = neg.len();
        neg.emit_instruction(OpCode::JMPGE_L, &[0, 0, 0, 0]);
        neg.emit_opcode(OpCode::LDLOC0);
        neg.emit_opcode(OpCode::LDLOC1);
        neg.emit_opcode(OpCode::SHR);
        neg.emit_opcode(OpCode::DROP);
        neg.emit_opcode(OpCode::LDLOC0);
        neg.emit_opcode(OpCode::INC);
        neg.emit_opcode(OpCode::STLOC0);
        let back_ip = neg.len() as i32;
        neg.emit_jump(OpCode::JMP_L, loop_ip - back_ip).unwrap();
        let exit_ip = neg.len() as i32;
        let mut neg_bytes = neg.to_array();
        neg_bytes[jge_ip + 1..jge_ip + 5].copy_from_slice(&(exit_ip - jge_ip as i32).to_le_bytes());
        neg_bytes.push(OpCode::LDLOC0.byte());
        neg_bytes.push(OpCode::RET.byte());

        assert_jit_parity(neg_bytes, ExecutionEngineLimits::default());
    }
}
