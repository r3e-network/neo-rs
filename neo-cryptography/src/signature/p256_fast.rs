#![allow(unsafe_code)]
//! High-throughput public-key NIST P-256 (`secp256r1`) ECDSA signature verifier
//! for x86-64 CPUs with ADX + BMI2 (`mulx`, `adcx`, `adox`, `pext`).
//!
//! Because ECDSA signature verification operates exclusively on public inputs
//! `(message_digest, r, s, Q)`, this verifier avoids constant-time full-table
//! scans, final `Z^{-2}` field inversions, and per-call `Q` table rebuilds:
//! - Inline x86-64 ADX/BMI2 (`mulx`/`adcx`/`adox`) Montgomery multiplication and
//!   squaring with Gueron-Krasnov zero-multiply P-256 reduction;
//! - Public binary extended GCD for `s^{-1} mod n`;
//! - Signed-digit Comb (`2*C - (2^B - 1) = k` for odd `k`, byte-aligned `d = 8`):
//!   - Static generator `G` table (`c = 2, w = 16, d = 8`, `B = 256`, 4 MiB, 16 mixed adds);
//!   - 2-hit promoted public-key `Q` table (`c = 3, w = 11, d = 8`, `B = 264`, 192 KiB/key,
//!     24 mixed adds) with a 4-slot thread-local front cache (zero lock contention);
//!   - Shamir-fused `u1*G + u2*Q` loop executes **only 7 doublings + 40 mixed adds**
//!     (with software prefetching 1 full iteration ahead hiding L2/L3 latency);
//! - Cold 1-shot keys use non-CT `w = 5` wNAF + static `G` Comb (zero build cost);
//! - Projective verification `X == r * Z^2 (mod p)` (plus `(r + n) * Z^2` when
//!   `r < p - n`), eliminating the final modular inversion entirely.
//!
//! No `(message, signature)` verdicts are ever cached: every call performs a complete
//! cryptographic ECDSA verification against the NIST P-256 curve equation.

use crate::Crypto;
use core::arch::asm;
use parking_lot::RwLock;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

// --- NIST P-256 prime field F_p constants (little-endian 64-bit limbs) ---
pub(super) const P: [u64; 4] = [
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
];
pub(super) const P_ONE_MONT: [u64; 4] = [
    0x0000_0000_0000_0001,
    0xffff_ffff_0000_0000,
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_fffe,
];
const P_R2_MONT: [u64; 4] = [
    0x0000_0000_0000_0003,
    0xffff_fffb_ffff_ffff,
    0xffff_ffff_ffff_fffe,
    0x0000_0004_ffff_fffd,
];
pub(super) const GX_MONT: [u64; 4] = [
    0x79e7_30d4_18a9_143c,
    0x75ba_95fc_5fed_b601,
    0x79fb_732b_7762_2510,
    0x1890_5f76_a537_55c6,
];
pub(super) const GY_MONT: [u64; 4] = [
    0xddf2_5357_ce95_560a,
    0x8b4a_b8e4_ba19_e45c,
    0xd2e8_8688_dd21_f325,
    0x8571_ff18_2588_5d85,
];
/// Curve parameter `b * 2^256 mod p` for NIST P-256 (`y^2 = x^3 - 3x + b`).
pub(super) const P_B_MONT: [u64; 4] = [
    0xd89c_df62_29c4_bddf,
    0xacf0_05cd_7884_3090,
    0xe5a2_20ab_f721_2ed6,
    0xdc30_061d_0487_4834,
];

// --- NIST P-256 scalar field F_n constants ---
const N: [u64; 4] = [
    0xf3b9_cac2_fc63_2551,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
];
const N_ONE_MONT: [u64; 4] = [
    0x0c46_353d_039c_daaf,
    0x4319_0552_58e8_617b,
    0x0000_0000_0000_0000,
    0x0000_0000_ffff_ffff,
];
const N0_INV: u64 = 0xccd1_c8aa_ee00_bc4f;
const P_MINUS_N: [u64; 4] = [
    0x0c46_353d_039c_daae,
    0x4319_0553_58e8_617b,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
];

// --- Byte-aligned Signed Comb (`d = 8`): no mask lookup tables needed ---
// Every bit position `t * 8 + i` falls at bit `i` of byte `t`, so BMI2 `PEXT`
// extracts all teeth with a single shifted `0x0101_0101_0101_0101u64 << i` mask.
pub(super) const BYTE_MASK_BASE: u64 = 0x0101_0101_0101_0101;

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn has_fast_p256_isa() -> bool {
    std::arch::is_x86_feature_detected!("adx") && std::arch::is_x86_feature_detected!("bmi2")
}

/// Element of `F_p` in Montgomery representation (`x * 2^256 mod p`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, align(32))]
pub(super) struct Fe(pub(super) [u64; 4]);

/// Affine point `(x, y)` in Montgomery coordinates (never point at infinity).
#[derive(Clone, Copy, Debug)]
#[repr(C, align(64))]
pub(super) struct AffPoint {
    pub(super) x: Fe,
    pub(super) y: Fe,
}

/// Jacobian projective point `(X, Y, Z)` in Montgomery coordinates (`Z == 0` => infinity).
#[derive(Clone, Copy, Debug)]
pub(super) struct JacPoint {
    pub(super) x: Fe,
    pub(super) y: Fe,
    pub(super) z: Fe,
}

/// Static generator `G` signed Comb (`c = 2, w = 16, d = 8`: 2 * 32768 points = 4 MiB).
struct GeneratorCombTable {
    base: AffPoint,
    comb0: Box<[AffPoint]>,
    comb1: Box<[AffPoint]>,
}

/// Per-pubkey `Q` signed Comb (`c = 3, w = 11, d = 8`: 3 * 1024 points = 192 KiB).
struct PubkeyCombTable {
    base: AffPoint,
    comb0: Box<[AffPoint; 1024]>,
    comb1: Box<[AffPoint; 1024]>,
    comb2: Box<[AffPoint; 1024]>,
}

const MAX_CACHED_Q_COMBS: usize = 64;
const MAX_SEEN_KEYS: usize = 2048;

struct QCombCache {
    seen_once: HashSet<[u8; 64]>,
    tables: HashMap<[u8; 64], Arc<PubkeyCombTable>>,
}

fn q_comb_cache() -> &'static RwLock<QCombCache> {
    static CACHE: OnceLock<RwLock<QCombCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        RwLock::new(QCombCache {
            seen_once: HashSet::with_capacity(64),
            tables: HashMap::with_capacity(MAX_CACHED_Q_COMBS),
        })
    })
}

/// 32-entry direct-mapped thread-local front cache avoiding global `RwLock` and
/// `Arc` atomic traffic on repeated verifications of active keys (covers all
/// 7 CNs + 21 council members without cyclic FIFO thrashing).
struct LocalQCache {
    slots: [Option<([u8; 64], Arc<PubkeyCombTable>)>; 32],
}

impl LocalQCache {
    const fn new() -> Self {
        Self {
            slots: [const { None }; 32],
        }
    }

    #[inline(always)]
    fn slot_index(xy: &[u8; 64]) -> usize {
        (xy[31] as usize) & 31
    }

    #[inline(always)]
    fn get_ptr(&self, xy: &[u8; 64]) -> Option<*const PubkeyCombTable> {
        if let Some((k, arc)) = &self.slots[Self::slot_index(xy)]
            && k == xy
        {
            return Some(Arc::as_ptr(arc));
        }
        None
    }

    fn insert(&mut self, xy: [u8; 64], arc: Arc<PubkeyCombTable>) -> *const PubkeyCombTable {
        let ptr = Arc::as_ptr(&arc);
        self.slots[Self::slot_index(&xy)] = Some((xy, arc));
        ptr
    }
}

thread_local! {
    static LOCAL_Q_CACHE: RefCell<LocalQCache> = const { RefCell::new(LocalQCache::new()) };
}

#[inline(always)]
fn adc_u64(a: u64, b: u64, carry: u64) -> (u64, u64) {
    let sum = u128::from(a) + u128::from(b) + u128::from(carry);
    (sum as u64, (sum >> 64) as u64)
}

#[inline(always)]
fn sbb_u64(a: u64, b: u64, borrow: u64) -> (u64, u64) {
    let (d1, b1) = a.overflowing_sub(b);
    let (d2, b2) = d1.overflowing_sub(borrow);
    (d2, u64::from(b1) + u64::from(b2))
}

#[inline(always)]
fn mac_u64(acc: u64, a: u64, b: u64, carry: u64) -> (u64, u64) {
    let prod = u128::from(a) * u128::from(b) + u128::from(acc) + u128::from(carry);
    (prod as u64, (prod >> 64) as u64)
}

#[inline(always)]
pub(super) fn cmp_u256(a: &[u64; 4], b: &[u64; 4]) -> core::cmp::Ordering {
    if a[3] != b[3] {
        return a[3].cmp(&b[3]);
    }
    if a[2] != b[2] {
        return a[2].cmp(&b[2]);
    }
    if a[1] != b[1] {
        return a[1].cmp(&b[1]);
    }
    a[0].cmp(&b[0])
}

#[inline(always)]
pub(super) fn is_zero_u256(a: &[u64; 4]) -> bool {
    (a[0] | a[1] | a[2] | a[3]) == 0
}

#[inline(always)]
pub(super) fn from_be_bytes_32(bytes: &[u8]) -> [u64; 4] {
    [
        u64::from_be_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31],
        ]),
        u64::from_be_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]),
        u64::from_be_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]),
        u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
    ]
}

// --- Field F_p Montgomery operations (x86-64 ADX + BMI2 inline asm) ---

/// Inline x86-64 branchless 10-register field addition `(a + b) mod p`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
pub(super) unsafe fn fe_add(a: Fe, b: Fe) -> Fe {
    let mut r0 = a.0[0];
    let mut r1 = a.0[1];
    let mut r2 = a.0[2];
    let mut r3 = a.0[3];
    let mut t0 = b.0[0];
    let mut t1 = b.0[1];
    let mut t2 = b.0[2];
    let mut t3 = b.0[3];
    // SAFETY: Pure register arithmetic; `t0..t3` hold `b` until added and are
    // then reused as scratch registers for `r - P`.
    unsafe {
        asm!(
            "add {r0}, {t0}",
            "adc {r1}, {t1}",
            "adc {r2}, {t2}",
            "adc {r3}, {t3}",
            "mov {c:e}, 0",
            "adc {c}, 0",
            "mov {t0}, {r0}",
            "mov {t1}, {r1}",
            "mov {t2}, {r2}",
            "mov {t3}, {r3}",
            "sub {t0}, -1",
            "mov {p}, 0x00000000ffffffff",
            "sbb {t1}, {p}",
            "sbb {t2}, 0",
            "mov {p}, 0xffffffff00000001",
            "sbb {t3}, {p}",
            "sbb {c}, 0",
            "cmovnc {r0}, {t0}",
            "cmovnc {r1}, {t1}",
            "cmovnc {r2}, {t2}",
            "cmovnc {r3}, {t3}",
            r0 = inout(reg) r0,
            r1 = inout(reg) r1,
            r2 = inout(reg) r2,
            r3 = inout(reg) r3,
            t0 = inout(reg) t0,
            t1 = inout(reg) t1,
            t2 = inout(reg) t2,
            t3 = inout(reg) t3,
            c = out(reg) _,
            p = out(reg) _,
            options(nostack, pure, nomem),
        );
    }
    let _ = (t0, t1, t2, t3);
    Fe([r0, r1, r2, r3])
}

/// Inline x86-64 branchless 10-register field subtraction `(a - b) mod p`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
pub(super) unsafe fn fe_sub(a: Fe, b: Fe) -> Fe {
    let mut r0 = a.0[0];
    let mut r1 = a.0[1];
    let mut r2 = a.0[2];
    let mut r3 = a.0[3];
    let mut t0 = b.0[0];
    let mut t1 = b.0[1];
    let mut t2 = b.0[2];
    let mut t3 = b.0[3];
    // SAFETY: Pure register arithmetic; `t0..t3` hold `b` until subtracted and
    // are then reused as scratch registers for `r + P`.
    unsafe {
        asm!(
            "sub {r0}, {t0}",
            "sbb {r1}, {t1}",
            "sbb {r2}, {t2}",
            "sbb {r3}, {t3}",
            "sbb {c}, {c}",
            "mov {t0}, {r0}",
            "mov {t1}, {r1}",
            "mov {t2}, {r2}",
            "mov {t3}, {r3}",
            "add {t0}, -1",
            "mov {p}, 0x00000000ffffffff",
            "adc {t1}, {p}",
            "adc {t2}, 0",
            "mov {p}, 0xffffffff00000001",
            "adc {t3}, {p}",
            "test {c}, {c}",
            "cmovnz {r0}, {t0}",
            "cmovnz {r1}, {t1}",
            "cmovnz {r2}, {t2}",
            "cmovnz {r3}, {t3}",
            r0 = inout(reg) r0,
            r1 = inout(reg) r1,
            r2 = inout(reg) r2,
            r3 = inout(reg) r3,
            t0 = inout(reg) t0,
            t1 = inout(reg) t1,
            t2 = inout(reg) t2,
            t3 = inout(reg) t3,
            c = out(reg) _,
            p = out(reg) _,
            options(nostack, pure, nomem),
        );
    }
    let _ = (t0, t1, t2, t3);
    Fe([r0, r1, r2, r3])
}

/// Inline x86-64 branchless field doubling `2 * a mod p`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
pub(super) unsafe fn fe_double(a: Fe) -> Fe {
    let mut r0 = a.0[0];
    let mut r1 = a.0[1];
    let mut r2 = a.0[2];
    let mut r3 = a.0[3];
    // SAFETY: Pure register arithmetic.
    unsafe {
        asm!(
            "add {r0}, {r0}",
            "adc {r1}, {r1}",
            "adc {r2}, {r2}",
            "adc {r3}, {r3}",
            "mov {c:e}, 0",
            "adc {c}, 0",
            "mov {t0}, {r0}",
            "mov {t1}, {r1}",
            "mov {t2}, {r2}",
            "mov {t3}, {r3}",
            "sub {t0}, -1",
            "mov {p}, 0x00000000ffffffff",
            "sbb {t1}, {p}",
            "sbb {t2}, 0",
            "mov {p}, 0xffffffff00000001",
            "sbb {t3}, {p}",
            "sbb {c}, 0",
            "cmovnc {r0}, {t0}",
            "cmovnc {r1}, {t1}",
            "cmovnc {r2}, {t2}",
            "cmovnc {r3}, {t3}",
            r0 = inout(reg) r0,
            r1 = inout(reg) r1,
            r2 = inout(reg) r2,
            r3 = inout(reg) r3,
            c = out(reg) _,
            t0 = out(reg) _,
            t1 = out(reg) _,
            t2 = out(reg) _,
            t3 = out(reg) _,
            p = out(reg) _,
            options(nostack, pure, nomem),
        );
    }
    Fe([r0, r1, r2, r3])
}

/// Inline x86-64 branchless 8-register field negation `-a mod p`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
unsafe fn fe_neg(a: Fe) -> Fe {
    let mut a0 = a.0[0];
    let a1 = a.0[1];
    let mut a2 = a.0[2];
    let a3 = a.0[3];
    let r0: u64;
    let r1: u64;
    let r2: u64;
    let r3: u64;
    // SAFETY: Pure register arithmetic. When `a == 0`, `a0 | a1 | a2 | a3 == 0`
    // sets `ZF = 1` and `a0 == 0`, so `cmovz` zeroes all 4 output limbs.
    unsafe {
        asm!(
            "mov {r0}, -1",
            "mov {r1}, 0x00000000ffffffff",
            "xor {r2:e}, {r2:e}",
            "mov {r3}, 0xffffffff00000001",
            "sub {r0}, {a0}",
            "sbb {r1}, {a1}",
            "sbb {r2}, {a2}",
            "sbb {r3}, {a3}",
            "or {a0}, {a1}",
            "or {a2}, {a3}",
            "or {a0}, {a2}",
            "cmovz {r0}, {a0}",
            "cmovz {r1}, {a0}",
            "cmovz {r2}, {a0}",
            "cmovz {r3}, {a0}",
            a0 = inout(reg) a0,
            a1 = in(reg) a1,
            a2 = inout(reg) a2,
            a3 = in(reg) a3,
            r0 = out(reg) r0,
            r1 = out(reg) r1,
            r2 = out(reg) r2,
            r3 = out(reg) r3,
            options(nostack, pure, nomem),
        );
    }
    let _ = (a0, a2);
    Fe([r0, r1, r2, r3])
}

/// Inline x86-64 ADX/BMI2 CIOS Montgomery multiplication modulo NIST P-256.
/// Uses dual carry chains (`adcx`/`adox`), `mulx`, unrolled cyclic register rotation,
/// Gueron-Krasnov zero-multiply reduction, and branchless `cmovnc` final reduction.
///
/// # Safety
/// Caller must verify CPU supports `adx` and `bmi2`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
pub(super) unsafe fn fe_mul(a: Fe, b: Fe) -> Fe {
    let out0: u64;
    let out1: u64;
    let out2: u64;
    let out3: u64;
    // SAFETY: Caller guarantees `adx` and `bmi2`; `a.0` and `b.0` are valid 32-byte
    // local arrays read strictly within `[0..32]` with no memory writes or stack use.
    unsafe {
        asm!(
            // --- Iteration 0: b[0] * a[0..4] ---
            "mov rdx, [rdi]",
            "mulx r9, r8, [rsi]",
            "mulx r10, rax, [rsi + 8]",
            "add r9, rax",
            "mulx r11, rax, [rsi + 16]",
            "adc r10, rax",
            "mulx r12, rax, [rsi + 24]",
            "adc r11, rax",
            "adc r12, 0",
            // Reduce m = r8 -> (r9, r10, r11, r12, r8)
            "mov rax, r8",
            "mov rcx, r8",
            "shl rax, 32",
            "shr rcx, 32",
            "mov r14, r8",
            "mov r15, r8",
            "sub r14, rax",
            "sbb r15, rcx",
            "add r9, rax",
            "adc r10, rcx",
            "adc r11, r14",
            "adc r12, r15",
            "mov r8d, 0",
            "adc r8, 0",

            // --- Iteration 1: acc = (r9, r10, r11, r12, r8) ---
            "mov rdx, [rdi + 8]",
            "xor eax, eax",
            "mulx rcx, rax, [rsi]",
            "adcx r9, rax",
            "adox r10, rcx",
            "mulx rcx, rax, [rsi + 8]",
            "adcx r10, rax",
            "adox r11, rcx",
            "mulx rcx, rax, [rsi + 16]",
            "adcx r11, rax",
            "adox r12, rcx",
            "mulx rcx, rax, [rsi + 24]",
            "adcx r12, rax",
            "adox r8, rcx",
            "mov eax, 0",
            "mov r13d, 0",
            "adcx r8, rax",
            "adox r13, rax",
            "adcx r13, rax",
            // Reduce m = r9 -> (r10, r11, r12, r8, r9)
            "mov rax, r9",
            "mov rcx, r9",
            "shl rax, 32",
            "shr rcx, 32",
            "mov r14, r9",
            "mov r15, r9",
            "sub r14, rax",
            "sbb r15, rcx",
            "add r10, rax",
            "adc r11, rcx",
            "adc r12, r14",
            "adc r8, r15",
            "adc r13, 0",
            "mov r9, r13",

            // --- Iteration 2: acc = (r10, r11, r12, r8, r9) ---
            "mov rdx, [rdi + 16]",
            "xor eax, eax",
            "mulx rcx, rax, [rsi]",
            "adcx r10, rax",
            "adox r11, rcx",
            "mulx rcx, rax, [rsi + 8]",
            "adcx r11, rax",
            "adox r12, rcx",
            "mulx rcx, rax, [rsi + 16]",
            "adcx r12, rax",
            "adox r8, rcx",
            "mulx rcx, rax, [rsi + 24]",
            "adcx r8, rax",
            "adox r9, rcx",
            "mov eax, 0",
            "mov r13d, 0",
            "adcx r9, rax",
            "adox r13, rax",
            "adcx r13, rax",
            // Reduce m = r10 -> (r11, r12, r8, r9, r10)
            "mov rax, r10",
            "mov rcx, r10",
            "shl rax, 32",
            "shr rcx, 32",
            "mov r14, r10",
            "mov r15, r10",
            "sub r14, rax",
            "sbb r15, rcx",
            "add r11, rax",
            "adc r12, rcx",
            "adc r8, r14",
            "adc r9, r15",
            "adc r13, 0",
            "mov r10, r13",

            // --- Iteration 3: acc = (r11, r12, r8, r9, r10) ---
            "mov rdx, [rdi + 24]",
            "xor eax, eax",
            "mulx rcx, rax, [rsi]",
            "adcx r11, rax",
            "adox r12, rcx",
            "mulx rcx, rax, [rsi + 8]",
            "adcx r12, rax",
            "adox r8, rcx",
            "mulx rcx, rax, [rsi + 16]",
            "adcx r8, rax",
            "adox r9, rcx",
            "mulx rcx, rax, [rsi + 24]",
            "adcx r9, rax",
            "adox r10, rcx",
            "mov eax, 0",
            "mov r13d, 0",
            "adcx r10, rax",
            "adox r13, rax",
            "adcx r13, rax",
            // Reduce m = r11 -> (r12, r8, r9, r10, r11)
            "mov rax, r11",
            "mov rcx, r11",
            "shl rax, 32",
            "shr rcx, 32",
            "mov r14, r11",
            "mov r15, r11",
            "sub r14, rax",
            "sbb r15, rcx",
            "add r12, rax",
            "adc r8, rcx",
            "adc r9, r14",
            "adc r10, r15",
            "adc r13, 0",
            "mov r11, r13",

            // --- Final branchless conditional subtract P from (r12, r8, r9, r10; carry=r11) ---
            "mov rax, r12",
            "mov rcx, r8",
            "mov r14, r9",
            "mov r15, r10",
            "sub rax, -1",
            "mov rdx, 0x00000000ffffffff",
            "sbb rcx, rdx",
            "sbb r14, 0",
            "mov rdx, 0xffffffff00000001",
            "sbb r15, rdx",
            "sbb r11, 0",
            "cmovnc r12, rax",
            "cmovnc r8, rcx",
            "cmovnc r9, r14",
            "cmovnc r10, r15",

            in("rsi") a.0.as_ptr(),
            in("rdi") b.0.as_ptr(),
            lateout("r12") out0,
            lateout("r8") out1,
            lateout("r9") out2,
            lateout("r10") out3,
            out("rax") _,
            out("rcx") _,
            out("rdx") _,
            out("r11") _,
            out("r13") _,
            out("r14") _,
            out("r15") _,
            options(nostack, readonly),
        );
    }
    Fe([out0, out1, out2, out3])
}

/// Inline x86-64 ADX/BMI2 dedicated Montgomery squaring (10 `mulx` + 4 zero-mul reductions).
///
/// # Safety
/// Caller must verify CPU supports `adx` and `bmi2`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
pub(super) unsafe fn fe_sqr(a: Fe) -> Fe {
    let out0: u64;
    let out1: u64;
    let out2: u64;
    let out3: u64;
    // SAFETY: Caller guarantees `adx` and `bmi2`; `a.0` is a valid 32-byte local array
    // read strictly within `[0..32]` with no memory writes or stack use.
    unsafe {
        asm!(
            // 1. Off-diagonal upper triangle (6 mulx -> r9..r14)
            "mov rdx, [rdi]",
            "mulx r10, r9, [rdi + 8]",
            "mulx r11, rax, [rdi + 16]",
            "add r10, rax",
            "mulx r12, rax, [rdi + 24]",
            "adc r11, rax",
            "adc r12, 0",

            "mov rdx, [rdi + 8]",
            "xor eax, eax",
            "mulx rcx, rax, [rdi + 16]",
            "adcx r11, rax",
            "adox r12, rcx",
            "mulx r13, rax, [rdi + 24]",
            "adcx r12, rax",
            "mov eax, 0",
            "adox r13, rax",
            "adcx r13, rax",

            "mov rdx, [rdi + 16]",
            "mulx r14, rax, [rdi + 24]",
            "add r13, rax",
            "adc r14, 0",

            // 2. Double off-diagonal sum into r9..r15
            "xor r15d, r15d",
            "add r9, r9",
            "adc r10, r10",
            "adc r11, r11",
            "adc r12, r12",
            "adc r13, r13",
            "adc r14, r14",
            "adc r15, 0",

            // 3. Add diagonal squares a[i]^2 (mulx preserves CF across limbs!)
            "mov rdx, [rdi]",
            "mulx rax, r8, rdx",
            "add r9, rax",
            "mov rdx, [rdi + 8]",
            "mulx rcx, rax, rdx",
            "adc r10, rax",
            "adc r11, rcx",
            "mov rdx, [rdi + 16]",
            "mulx rcx, rax, rdx",
            "adc r12, rax",
            "adc r13, rcx",
            "mov rdx, [rdi + 24]",
            "mulx rcx, rax, rdx",
            "adc r14, rax",
            "adc r15, rcx",

            // 4. Four Gueron-Krasnov Montgomery reduction steps (r8, r9, r10, r11)
            // Step 0: reduce r8; capture carry out of r15 into r8.
            "mov rax, r8",
            "mov rcx, r8",
            "shl rax, 32",
            "shr rcx, 32",
            "mov rdx, r8",
            "mov rsi, r8",
            "sub rdx, rax",
            "sbb rsi, rcx",
            "add r9, rax",
            "adc r10, rcx",
            "adc r11, rdx",
            "adc r12, rsi",
            "adc r13, 0",
            "adc r14, 0",
            "adc r15, 0",
            "mov r8d, 0",
            "adc r8, 0",

            // Step 1: reduce r9
            "mov rax, r9",
            "mov rcx, r9",
            "shl rax, 32",
            "shr rcx, 32",
            "mov rdx, r9",
            "mov rsi, r9",
            "sub rdx, rax",
            "sbb rsi, rcx",
            "add r10, rax",
            "adc r11, rcx",
            "adc r12, rdx",
            "adc r13, rsi",
            "adc r14, 0",
            "adc r15, 0",
            "adc r8, 0",

            // Step 2: reduce r10
            "mov rax, r10",
            "mov rcx, r10",
            "shl rax, 32",
            "shr rcx, 32",
            "mov rdx, r10",
            "mov rsi, r10",
            "sub rdx, rax",
            "sbb rsi, rcx",
            "add r11, rax",
            "adc r12, rcx",
            "adc r13, rdx",
            "adc r14, rsi",
            "adc r15, 0",
            "adc r8, 0",

            // Step 3: reduce r11 -> result in (r12, r13, r14, r15; carry=r8)
            "mov rax, r11",
            "mov rcx, r11",
            "shl rax, 32",
            "shr rcx, 32",
            "mov rdx, r11",
            "mov rsi, r11",
            "sub rdx, rax",
            "sbb rsi, rcx",
            "add r12, rax",
            "adc r13, rcx",
            "adc r14, rdx",
            "adc r15, rsi",
            "adc r8, 0",

            // 5. Final branchless conditional subtract P
            "mov rax, r12",
            "mov rcx, r13",
            "mov r9, r14",
            "mov r10, r15",
            "sub rax, -1",
            "mov rdx, 0x00000000ffffffff",
            "sbb rcx, rdx",
            "sbb r9, 0",
            "mov rdx, 0xffffffff00000001",
            "sbb r10, rdx",
            "sbb r8, 0",
            "cmovnc r12, rax",
            "cmovnc r13, rcx",
            "cmovnc r14, r9",
            "cmovnc r15, r10",

            in("rdi") a.0.as_ptr(),
            lateout("r12") out0,
            lateout("r13") out1,
            lateout("r14") out2,
            lateout("r15") out3,
            out("rax") _,
            out("rcx") _,
            out("rdx") _,
            out("rsi") _,
            out("r8") _,
            out("r9") _,
            out("r10") _,
            out("r11") _,
            options(nostack, readonly),
        );
    }
    Fe([out0, out1, out2, out3])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
pub(super) unsafe fn fe_to_mont(x: [u64; 4]) -> Fe {
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe { fe_mul(Fe(x), Fe(P_R2_MONT)) }
}

/// Computes `a^{-1} mod p` in Montgomery form via `a^{p - 2}` (used only during Comb build).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
unsafe fn fe_inv(a: Fe) -> Fe {
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        let x2 = fe_mul(fe_sqr(a), a);
        let x3 = fe_mul(fe_sqr(x2), a);
        let mut x6 = x3;
        for _ in 0..3 {
            x6 = fe_sqr(x6);
        }
        x6 = fe_mul(x6, x3);
        let mut x12 = x6;
        for _ in 0..6 {
            x12 = fe_sqr(x12);
        }
        x12 = fe_mul(x12, x6);
        let mut x15 = x12;
        for _ in 0..3 {
            x15 = fe_sqr(x15);
        }
        x15 = fe_mul(x15, x3);
        let mut x30 = x15;
        for _ in 0..15 {
            x30 = fe_sqr(x30);
        }
        x30 = fe_mul(x30, x15);
        let x31 = fe_mul(fe_sqr(x30), a);
        let x32 = fe_mul(fe_sqr(x31), a);

        let mut r = x32;
        for _ in 0..32 {
            r = fe_sqr(r);
        }
        r = fe_mul(r, a);
        for _ in 0..128 {
            r = fe_sqr(r);
        }
        r = fe_mul(r, x32);
        for _ in 0..32 {
            r = fe_sqr(r);
        }
        r = fe_mul(r, x32);
        for _ in 0..30 {
            r = fe_sqr(r);
        }
        r = fe_mul(r, x30);
        r = fe_sqr(r);
        r = fe_sqr(r);
        fe_mul(r, a)
    }
}

// --- Scalar field F_n operations ---

#[inline(always)]
fn scalar_cond_sub_n(r: [u64; 4], carry: u64) -> [u64; 4] {
    let (d0, b0) = sbb_u64(r[0], N[0], 0);
    let (d1, b1) = sbb_u64(r[1], N[1], b0);
    let (d2, b2) = sbb_u64(r[2], N[2], b1);
    let (d3, b3) = sbb_u64(r[3], N[3], b2);
    let use_d = carry != 0 || b3 == 0;
    let mask = 0u64.wrapping_sub(u64::from(use_d));
    [
        (r[0] & !mask) | (d0 & mask),
        (r[1] & !mask) | (d1 & mask),
        (r[2] & !mask) | (d2 & mask),
        (r[3] & !mask) | (d3 & mask),
    ]
}

#[cfg(test)]
#[inline(always)]
fn scalar_sub_n(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let (d0, b0) = sbb_u64(a[0], b[0], 0);
    let (d1, b1) = sbb_u64(a[1], b[1], b0);
    let (d2, b2) = sbb_u64(a[2], b[2], b1);
    let (d3, b3) = sbb_u64(a[3], b[3], b2);
    let mask = 0u64.wrapping_sub(b3);
    let (r0, c0) = adc_u64(d0, N[0] & mask, 0);
    let (r1, c1) = adc_u64(d1, N[1] & mask, c0);
    let (r2, c2) = adc_u64(d2, N[2] & mask, c1);
    let (r3, _) = adc_u64(d3, N[3] & mask, c2);
    [r0, r1, r2, r3]
}

/// Adds signed `a_sign * (a_abs * u_abs)` (5-limb 2's complement) to `acc`.
#[inline(always)]
fn add_signed_u256_mul_u64(acc: [u64; 5], x: [u64; 4], m: u64, neg: bool) -> [u64; 5] {
    let (p0, hi) = mac_u64(0, x[0], m, 0);
    let (p1, hi) = mac_u64(0, x[1], m, hi);
    let (p2, hi) = mac_u64(0, x[2], m, hi);
    let (p3, p4) = mac_u64(0, x[3], m, hi);
    if neg {
        let (r0, b0) = sbb_u64(acc[0], p0, 0);
        let (r1, b1) = sbb_u64(acc[1], p1, b0);
        let (r2, b2) = sbb_u64(acc[2], p2, b1);
        let (r3, b3) = sbb_u64(acc[3], p3, b2);
        let r4 = acc[4].wrapping_sub(p4).wrapping_sub(b3);
        [r0, r1, r2, r3, r4]
    } else {
        let (r0, c0) = adc_u64(acc[0], p0, 0);
        let (r1, c1) = adc_u64(acc[1], p1, c0);
        let (r2, c2) = adc_u64(acc[2], p2, c1);
        let (r3, c3) = adc_u64(acc[3], p3, c2);
        let r4 = acc[4].wrapping_add(p4).wrapping_add(c3);
        [r0, r1, r2, r3, r4]
    }
}

/// Converts a signed 5-limb 2's complement integer with `|x| < 2^256` into `(abs_u256, is_neg)`.
#[inline(always)]
fn signed5_abs(x: [u64; 5]) -> ([u64; 4], bool) {
    if (x[4] as i64) < 0 {
        let (n0, c0) = adc_u64(!x[0], 1, 0);
        let (n1, c1) = adc_u64(!x[1], 0, c0);
        let (n2, c2) = adc_u64(!x[2], 0, c1);
        let (n3, _) = adc_u64(!x[3], 0, c2);
        ([n0, n1, n2, n3], true)
    } else {
        ([x[0], x[1], x[2], x[3]], false)
    }
}

/// Arithmetic right shift of signed 5-limb 2's complement integer by 62 bits.
#[inline(always)]
fn signed5_sar62(s: [u64; 5]) -> [u64; 5] {
    [
        (s[0] >> 62) | (s[1] << 2),
        (s[1] >> 62) | (s[2] << 2),
        (s[2] >> 62) | (s[3] << 2),
        (s[3] >> 62) | (s[4] << 2),
        ((s[4] as i64) >> 62) as u64,
    ]
}

/// Computes `(u * d + v * e) / 2^62 mod N` for `d, e in [0, N)` and `|u| + |v| <= 2^62`.
#[inline(always)]
fn by_update_de(u: i64, d: [u64; 4], v: i64, e: [u64; 4]) -> [u64; 4] {
    let t = add_signed_u256_mul_u64([0; 5], d, u.unsigned_abs(), u < 0);
    let t = add_signed_u256_mul_u64(t, e, v.unsigned_abs(), v < 0);
    let m = t[0].wrapping_mul(N0_INV) & ((1u64 << 62) - 1);
    let s = add_signed_u256_mul_u64(t, N, m, false);
    let q = signed5_sar62(s);
    if (q[4] as i64) < 0 {
        let (r0, c0) = adc_u64(q[0], N[0], 0);
        let (r1, c1) = adc_u64(q[1], N[1], c0);
        let (r2, c2) = adc_u64(q[2], N[2], c1);
        let (r3, _) = adc_u64(q[3], N[3], c2);
        [r0, r1, r2, r3]
    } else {
        scalar_cond_sub_n([q[0], q[1], q[2], q[3]], q[4])
    }
}

/// Public Bernstein-Yang `divsteps62` modular inversion with hardware `tzcnt`
/// multi-bit zero skip, returning `s^{-1} * 2^256 mod n` (Montgomery form) directly
/// in <= 10 outer iterations so `u1 = mont_mul(z, s_inv_mont)` and
/// `u2 = mont_mul(r, s_inv_mont)` each take a single Montgomery multiplication.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
unsafe fn scalar_inv_mont_mod_n(s: [u64; 4]) -> [u64; 4] {
    let mut delta: i64 = 1;
    let mut f: [u64; 5] = [N[0], N[1], N[2], N[3], 0];
    let mut g: [u64; 5] = [s[0], s[1], s[2], s[3], 0];
    let mut d: [u64; 4] = [0; 4];
    let mut e: [u64; 4] = N_ONE_MONT;

    while (g[0] | g[1] | g[2] | g[3] | g[4]) != 0 {
        let mut f_lo = f[0];
        let mut g_lo = g[0];
        let mut u: i64 = 1;
        let mut v: i64 = 0;
        let mut q: i64 = 0;
        let mut r: i64 = 1;
        let mut k: u32 = 0;
        while k < 62 {
            if (g_lo & 1) == 0 {
                let tz = g_lo.trailing_zeros().min(62 - k);
                delta += i64::from(tz);
                g_lo >>= tz;
                u <<= tz;
                v <<= tz;
                k += tz;
            } else if delta > 0 {
                delta = 1 - delta;
                let nf = g_lo;
                g_lo = g_lo.wrapping_sub(f_lo) >> 1;
                f_lo = nf;
                let nu = q << 1;
                let nv = r << 1;
                q -= u;
                r -= v;
                u = nu;
                v = nv;
                k += 1;
            } else {
                delta += 1;
                g_lo = g_lo.wrapping_add(f_lo) >> 1;
                q += u;
                r += v;
                u <<= 1;
                v <<= 1;
                k += 1;
            }
        }
        let (f_abs, f_neg) = signed5_abs(f);
        let (g_abs, g_neg) = signed5_abs(g);
        let nf_sum = add_signed_u256_mul_u64([0; 5], f_abs, u.unsigned_abs(), (u < 0) ^ f_neg);
        let nf_sum = add_signed_u256_mul_u64(nf_sum, g_abs, v.unsigned_abs(), (v < 0) ^ g_neg);
        let ng_sum = add_signed_u256_mul_u64([0; 5], f_abs, q.unsigned_abs(), (q < 0) ^ f_neg);
        let ng_sum = add_signed_u256_mul_u64(ng_sum, g_abs, r.unsigned_abs(), (r < 0) ^ g_neg);
        f = signed5_sar62(nf_sum);
        g = signed5_sar62(ng_sum);

        let nd = by_update_de(u, d, v, e);
        if (g[0] | g[1] | g[2] | g[3] | g[4]) == 0 {
            d = nd;
            break;
        }
        let ne = by_update_de(q, d, r, e);
        d = nd;
        e = ne;
    }

    if (f[4] as i64) < 0 && !is_zero_u256(&d) {
        let (r0, b0) = sbb_u64(N[0], d[0], 0);
        let (r1, b1) = sbb_u64(N[1], d[1], b0);
        let (r2, b2) = sbb_u64(N[2], d[2], b1);
        let (r3, _) = sbb_u64(N[3], d[3], b2);
        [r0, r1, r2, r3]
    } else {
        d
    }
}

/// Montgomery multiplication `a * b * 2^{-256} mod n`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
unsafe fn scalar_mont_mul(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let mut r = [0u64; 5];
    for bi in b {
        let (t0, hi) = mac_u64(r[0], a[0], bi, 0);
        let (t1, hi) = mac_u64(r[1], a[1], bi, hi);
        let (t2, hi) = mac_u64(r[2], a[2], bi, hi);
        let (t3, hi) = mac_u64(r[3], a[3], bi, hi);
        let (t4, t5) = adc_u64(r[4], hi, 0);

        let m = t0.wrapping_mul(N0_INV);
        let (_, hi) = mac_u64(t0, m, N[0], 0);
        let (u0, hi) = mac_u64(t1, m, N[1], hi);
        let (u1, hi) = mac_u64(t2, m, N[2], hi);
        let (u2, hi) = mac_u64(t3, m, N[3], hi);
        let (u3, c) = adc_u64(t4, hi, 0);
        r = [u0, u1, u2, u3, t5 + c];
    }
    scalar_cond_sub_n([r[0], r[1], r[2], r[3]], r[4])
}

// --- Elliptic curve Jacobian/Affine arithmetic (a = -3) ---

impl JacPoint {
    pub(super) const INFINITY: Self = Self {
        x: Fe([0; 4]),
        y: Fe([0; 4]),
        z: Fe([0; 4]),
    };

    #[inline(always)]
    fn is_infinity(&self) -> bool {
        is_zero_u256(&self.z.0)
    }

    /// Jacobian doubling for `a = -3` (`dbl-2001-b`: 3M + 5S).
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "adx,bmi2")]
    #[inline]
    pub(super) unsafe fn double(&self) -> Self {
        if self.is_infinity() || is_zero_u256(&self.y.0) {
            return Self::INFINITY;
        }
        // SAFETY: Caller guarantees `adx,bmi2`.
        unsafe {
            let delta = fe_sqr(self.z);
            let gamma = fe_sqr(self.y);
            let beta = fe_mul(self.x, gamma);
            let x_minus_d = fe_sub(self.x, delta);
            let x_plus_d = fe_add(self.x, delta);
            let t = fe_mul(x_minus_d, x_plus_d);
            let alpha = fe_add(fe_double(t), t);

            let beta4 = fe_double(fe_double(beta));
            let beta8 = fe_double(beta4);
            let x3 = fe_sub(fe_sqr(alpha), beta8);

            let y_plus_z = fe_add(self.y, self.z);
            let z3 = fe_sub(fe_sub(fe_sqr(y_plus_z), gamma), delta);

            let gamma2 = fe_sqr(gamma);
            let gamma2_8 = fe_double(fe_double(fe_double(gamma2)));
            let y3 = fe_sub(fe_mul(alpha, fe_sub(beta4, x3)), gamma2_8);

            Self {
                x: x3,
                y: y3,
                z: z3,
            }
        }
    }

    /// Mixed Jacobian + Affine addition (`madd-2004-hmv`: 8M + 3S, only 7 linear
    /// field ops vs 15 in `madd-2007-bl`) with full edge-case handling
    /// (`infinity`, `P == Q`, `P == -Q`).
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "adx,bmi2")]
    #[inline]
    pub(super) unsafe fn add_mixed(&self, qx: Fe, qy: Fe) -> Self {
        if self.is_infinity() {
            return Self {
                x: qx,
                y: qy,
                z: Fe(P_ONE_MONT),
            };
        }
        // SAFETY: Caller guarantees `adx,bmi2`.
        unsafe {
            let z1z1 = fe_sqr(self.z);
            let u2 = fe_mul(qx, z1z1);
            let s2 = fe_mul(qy, fe_mul(self.z, z1z1));
            let h = fe_sub(u2, self.x);
            let r = fe_sub(s2, self.y);
            if is_zero_u256(&h.0) {
                if is_zero_u256(&r.0) {
                    return self.double();
                }
                return Self::INFINITY;
            }
            let hh = fe_sqr(h);
            let hhh = fe_mul(h, hh);
            let v = fe_mul(self.x, hh);
            let x3 = fe_sub(fe_sub(fe_sqr(r), hhh), fe_double(v));
            let y3 = fe_sub(fe_mul(r, fe_sub(v, x3)), fe_mul(self.y, hhh));
            let z3 = fe_mul(self.z, h);
            Self {
                x: x3,
                y: y3,
                z: z3,
            }
        }
    }

    /// General Jacobian + Jacobian addition (used only while building Comb/wNAF tables).
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "adx,bmi2")]
    pub(super) unsafe fn add_jac(&self, rhs: &Self) -> Self {
        if self.is_infinity() {
            return *rhs;
        }
        if rhs.is_infinity() {
            return *self;
        }
        // SAFETY: Caller guarantees `adx,bmi2`.
        unsafe {
            let z1z1 = fe_sqr(self.z);
            let z2z2 = fe_sqr(rhs.z);
            let u1 = fe_mul(self.x, z2z2);
            let u2 = fe_mul(rhs.x, z1z1);
            let s1 = fe_mul(self.y, fe_mul(rhs.z, z2z2));
            let s2 = fe_mul(rhs.y, fe_mul(self.z, z1z1));
            let h = fe_sub(u2, u1);
            let r_half = fe_sub(s2, s1);
            if is_zero_u256(&h.0) {
                if is_zero_u256(&r_half.0) {
                    return self.double();
                }
                return Self::INFINITY;
            }
            let r = fe_double(r_half);
            let hh = fe_sqr(h);
            let i = fe_double(fe_double(hh));
            let j = fe_mul(h, i);
            let v = fe_mul(u1, i);
            let x3 = fe_sub(fe_sub(fe_sqr(r), j), fe_double(v));
            let y3 = fe_sub(fe_mul(r, fe_sub(v, x3)), fe_double(fe_mul(s1, j)));
            let z3 = fe_mul(fe_sub(fe_sub(fe_sqr(fe_add(self.z, rhs.z)), z1z1), z2z2), h);
            Self {
                x: x3,
                y: y3,
                z: z3,
            }
        }
    }
}

/// Converts a slice of non-infinity Jacobian points to affine using 1 field inversion.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
pub(super) unsafe fn batch_to_affine(points: &[JacPoint], out: &mut [AffPoint]) -> bool {
    debug_assert_eq!(points.len(), out.len());
    let n = points.len();
    if n == 0 {
        return true;
    }
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        let mut prods = Vec::with_capacity(n);
        let mut acc = Fe(P_ONE_MONT);
        for p in points {
            if p.is_infinity() {
                return false;
            }
            acc = fe_mul(acc, p.z);
            prods.push(acc);
        }
        let mut inv = fe_inv(acc);
        for i in (0..n).rev() {
            let z_inv = if i == 0 {
                inv
            } else {
                fe_mul(inv, prods[i - 1])
            };
            inv = fe_mul(inv, points[i].z);
            let z_inv2 = fe_sqr(z_inv);
            let z_inv3 = fe_mul(z_inv2, z_inv);
            out[i] = AffPoint {
                x: fe_mul(points[i].x, z_inv2),
                y: fe_mul(points[i].y, z_inv3),
            };
        }
        true
    }
}

/// Fills one signed-Comb table of size `2^{w-1}` for teeth `teeth[0..w]`.
/// Entry `idx` stores `T_{w-1} + sum_{t=0..w-2} (2 * bit(idx, t) - 1) * T_t`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
pub(super) unsafe fn fill_signed_comb_jac(teeth: &[JacPoint], dst: &mut [JacPoint]) {
    let w = teeth.len();
    let entries = 1usize << (w - 1);
    debug_assert_eq!(dst.len(), entries);
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        // Compute `2 * T_t` for t = 0..w-1 and initial `dst[0] = T_{w-1} - sum_{t=0..w-2} T_t`.
        let mut two_t = Vec::with_capacity(w - 1);
        let mut base = teeth[w - 1];
        for tooth in &teeth[..(w - 1)] {
            let neg_t = JacPoint {
                x: tooth.x,
                y: fe_neg(tooth.y),
                z: tooth.z,
            };
            base = base.add_jac(&neg_t);
            two_t.push(tooth.double());
        }
        dst[0] = base;
        for idx in 1..entries {
            let low = idx.isolate_lowest_one();
            let bit = low.trailing_zeros() as usize;
            let prev = idx ^ low;
            dst[idx] = dst[prev].add_jac(&two_t[bit]);
        }
    }
}

/// Builds the static generator `G` signed Comb (`c = 2, w = 16, d = 8`, 4 MiB).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
unsafe fn build_generator_comb_table() -> GeneratorCombTable {
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        let base = AffPoint {
            x: Fe(GX_MONT),
            y: Fe(GY_MONT),
        };
        let mut teeth = [JacPoint::INFINITY; 32];
        let mut cur = JacPoint {
            x: base.x,
            y: base.y,
            z: Fe(P_ONE_MONT),
        };
        teeth[0] = cur;
        for slot in &mut teeth[1..] {
            for _ in 0..8 {
                cur = cur.double();
            }
            *slot = cur;
        }
        let mut jac_all = vec![JacPoint::INFINITY; 65536];
        fill_signed_comb_jac(&teeth[0..16], &mut jac_all[0..32768]);
        fill_signed_comb_jac(&teeth[16..32], &mut jac_all[32768..65536]);

        let dummy = AffPoint {
            x: Fe([0; 4]),
            y: Fe([0; 4]),
        };
        let mut aff_all = vec![dummy; 65536];
        assert!(
            batch_to_affine(&jac_all, &mut aff_all),
            "P-256 generator signed comb cannot contain infinity"
        );
        let mut comb0 = vec![dummy; 32768].into_boxed_slice();
        let mut comb1 = vec![dummy; 32768].into_boxed_slice();
        comb0.copy_from_slice(&aff_all[0..32768]);
        comb1.copy_from_slice(&aff_all[32768..65536]);
        GeneratorCombTable { base, comb0, comb1 }
    }
}

/// Builds a per-pubkey `Q` signed Comb (`c = 3, w = 11, d = 8`, 192 KiB).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
unsafe fn build_pubkey_comb_table(base: AffPoint) -> Option<PubkeyCombTable> {
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        let mut teeth = [JacPoint::INFINITY; 33];
        let mut cur = JacPoint {
            x: base.x,
            y: base.y,
            z: Fe(P_ONE_MONT),
        };
        teeth[0] = cur;
        for slot in &mut teeth[1..] {
            for _ in 0..8 {
                cur = cur.double();
            }
            *slot = cur;
        }
        let mut jac_all = vec![JacPoint::INFINITY; 3072];
        fill_signed_comb_jac(&teeth[0..11], &mut jac_all[0..1024]);
        fill_signed_comb_jac(&teeth[11..22], &mut jac_all[1024..2048]);
        fill_signed_comb_jac(&teeth[22..33], &mut jac_all[2048..3072]);

        let dummy = AffPoint {
            x: Fe([0; 4]),
            y: Fe([0; 4]),
        };
        let mut aff_all = vec![dummy; 3072];
        if !batch_to_affine(&jac_all, &mut aff_all) {
            return None;
        }
        let mut comb0 = Box::new([dummy; 1024]);
        let mut comb1 = Box::new([dummy; 1024]);
        let mut comb2 = Box::new([dummy; 1024]);
        comb0.copy_from_slice(&aff_all[0..1024]);
        comb1.copy_from_slice(&aff_all[1024..2048]);
        comb2.copy_from_slice(&aff_all[2048..3072]);
        Some(PubkeyCombTable {
            base,
            comb0,
            comb1,
            comb2,
        })
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
unsafe fn generator_comb_table() -> &'static GeneratorCombTable {
    static G_TABLE: OnceLock<GeneratorCombTable> = OnceLock::new();
    G_TABLE.get_or_init(|| {
        // SAFETY: Caller guarantees `adx,bmi2`.
        unsafe { build_generator_comb_table() }
    })
}

/// Encodes non-zero `k < 2^256` into `(C_limbs[4], was_even)` for `B = 256`
/// signed Comb: `C = ((k_odd - 1) >> 1) | (1 << 255)` fits in 256 bits exactly.
#[inline(always)]
pub(super) fn encode_signed_comb_scalar_256(k: [u64; 4]) -> ([u64; 4], bool) {
    let was_even = (k[0] & 1) == 0;
    let k_odd = if was_even {
        let (d0, b0) = sbb_u64(k[0], 1, 0);
        let (d1, b1) = sbb_u64(k[1], 0, b0);
        let (d2, b2) = sbb_u64(k[2], 0, b1);
        let (d3, _) = sbb_u64(k[3], 0, b2);
        [d0, d1, d2, d3]
    } else {
        k
    };
    let c0 = (k_odd[0] >> 1) | (k_odd[1] << 63);
    let c1 = (k_odd[1] >> 1) | (k_odd[2] << 63);
    let c2 = (k_odd[2] >> 1) | (k_odd[3] << 63);
    let c3 = (k_odd[3] >> 1) | (1u64 << 63);
    ([c0, c1, c2, c3], was_even)
}

/// Encodes non-zero `k` into `(C_limbs[5], was_even)` for `B`-bit signed Comb (`B > 256`):
/// if `k` is odd: `k_odd = k`; if `k` is even: `k_odd = k - 1` (caller adds `+base` once).
/// `C = ((k_odd - 1) >> 1) | (1 << (B - 1))`.
#[inline(always)]
fn encode_signed_comb_scalar(k: [u64; 4], top_bit_in_c4: u64) -> ([u64; 5], bool) {
    let was_even = (k[0] & 1) == 0;
    let k_odd = if was_even {
        let (d0, b0) = sbb_u64(k[0], 1, 0);
        let (d1, b1) = sbb_u64(k[1], 0, b0);
        let (d2, b2) = sbb_u64(k[2], 0, b1);
        let (d3, _) = sbb_u64(k[3], 0, b2);
        [d0, d1, d2, d3]
    } else {
        k
    };
    // `(k_odd - 1) >> 1` equals `k_odd >> 1` because bit 0 of `k_odd` is 1.
    let c0 = (k_odd[0] >> 1) | (k_odd[1] << 63);
    let c1 = (k_odd[1] >> 1) | (k_odd[2] << 63);
    let c2 = (k_odd[2] >> 1) | (k_odd[3] << 63);
    let c3 = k_odd[3] >> 1;
    ([c0, c1, c2, c3, top_bit_in_c4], was_even)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
unsafe fn add_signed_entry(
    acc: JacPoint,
    table: &[AffPoint],
    bits: usize,
    mask_low: usize,
) -> JacPoint {
    let top = bits > mask_low;
    let low = bits & mask_low;
    let idx = if top { low } else { low ^ mask_low };
    // SAFETY: `idx <= mask_low < table.len()` by construction of `mask_low = table.len() - 1`.
    let pt = unsafe { *table.get_unchecked(idx) };
    // SAFETY: Caller guarantees `adx,bmi2`.
    let y = if top { pt.y } else { unsafe { fe_neg(pt.y) } };
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe { acc.add_mixed(pt.x, y) }
}

/// Shamir-fused `u1 * G + u2 * Q` using byte-aligned Signed Comb tables (`d = 8`):
/// **7 doublings + 16 (`G`) + 24 (`Q`) = 7 doublings + 40 mixed affine additions**.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[inline]
unsafe fn mul_add_signed_comb(
    u1: [u64; 4],
    u2: [u64; 4],
    g: &GeneratorCombTable,
    q: &PubkeyCombTable,
) -> JacPoint {
    use core::arch::x86_64::_pext_u64;
    let u1_nz = !is_zero_u256(&u1);
    let u2_nz = !is_zero_u256(&u2);
    let (cg, g_even) = if u1_nz {
        encode_signed_comb_scalar_256(u1) // B = 256
    } else {
        ([0; 4], false)
    };
    let (cq, q_even) = if u2_nz {
        encode_signed_comb_scalar(u2, 1u64 << 7) // B = 264 -> bit 263 = c4 bit 7
    } else {
        ([0; 5], false)
    };

    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        use core::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};

        #[inline(always)]
        unsafe fn prefetch_signed(table: &[AffPoint], bits: usize, mask_low: usize) {
            let idx = if bits > mask_low {
                bits & mask_low
            } else {
                (bits & mask_low) ^ mask_low
            };
            // SAFETY: `idx <= mask_low < table.len()`.
            unsafe {
                _mm_prefetch(table.as_ptr().add(idx).cast::<i8>(), _MM_HINT_T0);
            }
        }

        // Pre-extract all 8 iteration indices with byte-aligned PEXT so we can
        // prefetch iteration `i - 1` cache lines ~650 ns ahead of consumption.
        let mut g0_idx = [0u16; 8];
        let mut g1_idx = [0u16; 8];
        let mut q0_idx = [0u16; 8];
        let mut q1_idx = [0u16; 8];
        let mut q2_idx = [0u16; 8];
        if u1_nz {
            for i in 0..8usize {
                let mask = BYTE_MASK_BASE << i;
                g0_idx[i] = (_pext_u64(cg[0], mask) | (_pext_u64(cg[1], mask) << 8)) as u16;
                g1_idx[i] = (_pext_u64(cg[2], mask) | (_pext_u64(cg[3], mask) << 8)) as u16;
            }
            prefetch_signed(&g.comb0, g0_idx[7] as usize, 32767);
            prefetch_signed(&g.comb1, g1_idx[7] as usize, 32767);
        }
        if u2_nz {
            for i in 0..8usize {
                let mask = BYTE_MASK_BASE << i;
                q0_idx[i] = (_pext_u64(cq[0], mask)
                    | (_pext_u64(cq[1], mask & 0x0000_0000_00ff_ffff) << 8))
                    as u16;
                q1_idx[i] = (_pext_u64(cq[1], mask & 0xffff_ffff_ff00_0000)
                    | (_pext_u64(cq[2], mask & 0x0000_ffff_ffff_ffff) << 5))
                    as u16;
                q2_idx[i] = (_pext_u64(cq[2], mask & 0xffff_0000_0000_0000)
                    | (_pext_u64(cq[3], mask) << 2)
                    | (u64::from(i == 7) << 10)) as u16;
            }
            prefetch_signed(q.comb0.as_slice(), q0_idx[7] as usize, 1023);
            prefetch_signed(q.comb1.as_slice(), q1_idx[7] as usize, 1023);
            prefetch_signed(q.comb2.as_slice(), q2_idx[7] as usize, 1023);
        }

        let mut acc = JacPoint::INFINITY;
        for i in (0..8usize).rev() {
            if i > 0 {
                if u1_nz {
                    prefetch_signed(&g.comb0, g0_idx[i - 1] as usize, 32767);
                    prefetch_signed(&g.comb1, g1_idx[i - 1] as usize, 32767);
                }
                if u2_nz {
                    prefetch_signed(q.comb0.as_slice(), q0_idx[i - 1] as usize, 1023);
                    prefetch_signed(q.comb1.as_slice(), q1_idx[i - 1] as usize, 1023);
                    prefetch_signed(q.comb2.as_slice(), q2_idx[i - 1] as usize, 1023);
                }
            }
            if !acc.is_infinity() {
                acc = acc.double();
            }
            if u1_nz {
                acc = add_signed_entry(acc, &g.comb0, g0_idx[i] as usize, 32767);
                acc = add_signed_entry(acc, &g.comb1, g1_idx[i] as usize, 32767);
            }
            if u2_nz {
                acc = add_signed_entry(acc, q.comb0.as_slice(), q0_idx[i] as usize, 1023);
                acc = add_signed_entry(acc, q.comb1.as_slice(), q1_idx[i] as usize, 1023);
                acc = add_signed_entry(acc, q.comb2.as_slice(), q2_idx[i] as usize, 1023);
            }
        }
        if g_even {
            acc = acc.add_mixed(g.base.x, g.base.y);
        }
        if q_even {
            acc = acc.add_mixed(q.base.x, q.base.y);
        }
        acc
    }
}

#[inline(always)]
fn u256_shr1(x: &mut [u64; 4]) {
    x[0] = (x[0] >> 1) | (x[1] << 63);
    x[1] = (x[1] >> 1) | (x[2] << 63);
    x[2] = (x[2] >> 1) | (x[3] << 63);
    x[3] >>= 1;
}

/// Computes `w = 5` non-adjacent form (wNAF) digits of `k`.
fn compute_wnaf_w5(k: [u64; 4]) -> ([i8; 257], usize) {
    let mut digits = [0i8; 257];
    let mut cur = k;
    let mut len = 0usize;
    while !is_zero_u256(&cur) {
        if (cur[0] & 1) != 0 {
            let mut d = (cur[0] & 31) as i8;
            if d >= 16 {
                d -= 32;
                let add = (-d) as u64;
                let (s0, c0) = adc_u64(cur[0], add, 0);
                let (s1, c1) = adc_u64(cur[1], 0, c0);
                let (s2, c2) = adc_u64(cur[2], 0, c1);
                let (s3, _) = adc_u64(cur[3], 0, c2);
                cur = [s0, s1, s2, s3];
            } else {
                let sub = d as u64;
                let (d0, b0) = sbb_u64(cur[0], sub, 0);
                let (d1, b1) = sbb_u64(cur[1], 0, b0);
                let (d2, b2) = sbb_u64(cur[2], 0, b1);
                let (d3, _) = sbb_u64(cur[3], 0, b2);
                cur = [d0, d1, d2, d3];
            }
            digits[len] = d;
        }
        u256_shr1(&mut cur);
        len += 1;
    }
    (digits, len)
}

/// Cold 1-shot path: `u1 * G` via static signed Comb (9 doublings + 20 mixed adds)
/// plus `u2 * Q` via non-CT `w = 5` wNAF (zero per-key Comb build cost).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
unsafe fn mul_add_cold_wnaf(
    u1: [u64; 4],
    u2: [u64; 4],
    g: &GeneratorCombTable,
    q: AffPoint,
) -> Option<JacPoint> {
    use core::arch::x86_64::_pext_u64;
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        let mut r_g = JacPoint::INFINITY;
        if !is_zero_u256(&u1) {
            let (cg, g_even) = encode_signed_comb_scalar_256(u1);
            for i in (0..8usize).rev() {
                if !r_g.is_infinity() {
                    r_g = r_g.double();
                }
                let mask = BYTE_MASK_BASE << i;
                let b0 = (_pext_u64(cg[0], mask) | (_pext_u64(cg[1], mask) << 8)) as usize;
                r_g = add_signed_entry(r_g, &g.comb0, b0, 32767);

                let b1 = (_pext_u64(cg[2], mask) | (_pext_u64(cg[3], mask) << 8)) as usize;
                r_g = add_signed_entry(r_g, &g.comb1, b1, 32767);
            }
            if g_even {
                r_g = r_g.add_mixed(g.base.x, g.base.y);
            }
        }

        let (wnaf, wlen) = compute_wnaf_w5(u2);
        if wlen == 0 {
            return Some(r_g);
        }
        let q_jac = JacPoint {
            x: q.x,
            y: q.y,
            z: Fe(P_ONE_MONT),
        };
        let q2 = q_jac.double();
        let mut odd_jac = [JacPoint::INFINITY; 8];
        odd_jac[0] = q_jac;
        for i in 1..8 {
            odd_jac[i] = odd_jac[i - 1].add_jac(&q2);
        }
        let dummy = AffPoint {
            x: Fe([0; 4]),
            y: Fe([0; 4]),
        };
        let mut odd_aff = [dummy; 8];
        if !batch_to_affine(&odd_jac, &mut odd_aff) {
            return None;
        }

        let mut r_q = JacPoint::INFINITY;
        for i in (0..wlen).rev() {
            if !r_q.is_infinity() {
                r_q = r_q.double();
            }
            let d = wnaf[i];
            if d > 0 {
                let pt = odd_aff[((d - 1) >> 1) as usize];
                r_q = r_q.add_mixed(pt.x, pt.y);
            } else if d < 0 {
                let pt = odd_aff[(((-d) - 1) >> 1) as usize];
                r_q = r_q.add_mixed(pt.x, fe_neg(pt.y));
            }
        }
        Some(r_g.add_jac(&r_q))
    }
}

/// Global cache lookup / 2-hit promotion for `Q` signed Comb table.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
#[cold]
unsafe fn lookup_or_promote_q_comb_slow(
    xy: &[u8; 64],
    q: AffPoint,
) -> Option<Arc<PubkeyCombTable>> {
    {
        let guard = q_comb_cache().read();
        if let Some(table) = guard.tables.get(xy) {
            return Some(Arc::clone(table));
        }
        if !guard.seen_once.contains(xy) {
            drop(guard);
            let mut w = q_comb_cache().write();
            if let Some(table) = w.tables.get(xy) {
                return Some(Arc::clone(table));
            }
            if w.seen_once.len() >= MAX_SEEN_KEYS {
                w.seen_once.clear();
            }
            w.seen_once.insert(*xy);
            return None;
        }
    }
    // SAFETY: Caller guarantees `adx,bmi2`.
    let table = Arc::new(unsafe { build_pubkey_comb_table(q)? });
    let mut w = q_comb_cache().write();
    if let Some(existing) = w.tables.get(xy) {
        return Some(Arc::clone(existing));
    }
    if w.tables.len() >= MAX_CACHED_Q_COMBS {
        w.tables.clear();
    }
    w.seen_once.remove(xy);
    w.tables.insert(*xy, Arc::clone(&table));
    Some(table)
}

/// Core prehash ECDSA P-256 verification against a pre-validated 65-byte uncompressed
/// SEC1 public key (`uncompressed[0] == 0x04`) and raw 64-byte `(r, s)`.
///
/// # Safety
/// Caller must verify `has_fast_p256_isa()` is true.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
pub(crate) unsafe fn verify_prehash_uncompressed_fast(
    digest: &[u8; 32],
    signature: &[u8; 64],
    uncompressed_public_key: &[u8; 65],
) -> Option<bool> {
    if uncompressed_public_key[0] != 0x04 {
        return None;
    }
    let r = from_be_bytes_32(&signature[..32]);
    let s = from_be_bytes_32(&signature[32..]);
    if is_zero_u256(&r)
        || cmp_u256(&r, &N) != core::cmp::Ordering::Less
        || is_zero_u256(&s)
        || cmp_u256(&s, &N) != core::cmp::Ordering::Less
    {
        return Some(false);
    }

    let mut z = from_be_bytes_32(digest);
    if cmp_u256(&z, &N) != core::cmp::Ordering::Less {
        let (d0, b0) = sbb_u64(z[0], N[0], 0);
        let (d1, b1) = sbb_u64(z[1], N[1], b0);
        let (d2, b2) = sbb_u64(z[2], N[2], b1);
        let (d3, _) = sbb_u64(z[3], N[3], b2);
        z = [d0, d1, d2, d3];
    }

    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        let s_inv_mont = scalar_inv_mont_mod_n(s);
        let u1 = scalar_mont_mul(z, s_inv_mont);
        let u2 = scalar_mont_mul(r, s_inv_mont);

        let xy: &[u8; 64] = uncompressed_public_key[1..65].try_into().ok()?;

        // Prefer 4-way SIMD AVX-IFMA (`vpmadd52luq`/`vpmadd52huq`) when supported;
        // falls back cleanly on cold 1-shot keys or exceptional EC lanes.
        let validated_q = if super::p256_ifma::has_ifma_p256_isa() {
            match super::p256_ifma::try_mul_add_ifma(u1, u2, xy) {
                super::p256_ifma::IfmaOutcome::Done(pt) => {
                    if pt.is_infinity() {
                        return Some(false);
                    }
                    // Skip the fallback block below using a direct label/variable.
                    let z2 = fe_sqr(pt.z);
                    let lhs = fe_mul(fe_to_mont(r), z2);
                    if lhs == pt.x {
                        return Some(true);
                    }
                    let mut r_plus_n = [0u64; 4];
                    let mut c = 0u64;
                    for i in 0..4 {
                        let (sum, carry) = adc_u64(r[i], N[i], c);
                        r_plus_n[i] = sum;
                        c = carry;
                    }
                    if c == 0 && cmp_u256(&r_plus_n, &P) == core::cmp::Ordering::Less {
                        return Some(fe_mul(fe_to_mont(r_plus_n), z2) == pt.x);
                    }
                    return Some(false);
                }
                super::p256_ifma::IfmaOutcome::InvalidPoint => return Some(false),
                super::p256_ifma::IfmaOutcome::ColdOneShot(q) => {
                    let g_table = generator_comb_table();
                    let res = mul_add_cold_wnaf(u1, u2, g_table, q)?;
                    if res.is_infinity() {
                        return Some(false);
                    }
                    let z2 = fe_sqr(res.z);
                    let lhs = fe_mul(fe_to_mont(r), z2);
                    if lhs == res.x {
                        return Some(true);
                    }
                    let mut r_plus_n = [0u64; 4];
                    let mut c = 0u64;
                    for i in 0..4 {
                        let (sum, carry) = adc_u64(r[i], N[i], c);
                        r_plus_n[i] = sum;
                        c = carry;
                    }
                    if c == 0 && cmp_u256(&r_plus_n, &P) == core::cmp::Ordering::Less {
                        return Some(fe_mul(fe_to_mont(r_plus_n), z2) == res.x);
                    }
                    return Some(false);
                }
                super::p256_ifma::IfmaOutcome::Fallback(q_opt) => q_opt,
            }
        } else {
            None
        };

        let g_table = generator_comb_table();
        let res = LOCAL_Q_CACHE.with(|cell| -> Option<JacPoint> {
            if let Some(ptr) = cell.borrow().get_ptr(xy) {
                // SAFETY: `Arc<PubkeyCombTable>` stays alive inside `cell` for the
                // entire duration of this closure; no mutation occurs during the borrow.
                let q_ref = &*ptr;
                return Some(mul_add_signed_comb(u1, u2, g_table, q_ref));
            }
            let q = match validated_q {
                Some(q) => q,
                None => {
                    let qx_raw = from_be_bytes_32(&xy[..32]);
                    let qy_raw = from_be_bytes_32(&xy[32..]);
                    if cmp_u256(&qx_raw, &P) != core::cmp::Ordering::Less
                        || cmp_u256(&qy_raw, &P) != core::cmp::Ordering::Less
                    {
                        return Some(JacPoint::INFINITY);
                    }
                    let q = AffPoint {
                        x: fe_to_mont(qx_raw),
                        y: fe_to_mont(qy_raw),
                    };
                    // Verify NIST P-256 curve membership: y^2 == x^3 - 3x + b (mod p).
                    // Since `b != 0 (mod p)`, this also rejects `(0, 0)` and any off-curve point
                    // before caching or scalar multiplication.
                    let y2 = fe_sqr(q.y);
                    let x3 = fe_mul(fe_sqr(q.x), q.x);
                    let three_x = fe_add(fe_double(q.x), q.x);
                    let rhs = fe_add(fe_sub(x3, three_x), Fe(P_B_MONT));
                    if y2 != rhs {
                        return Some(JacPoint::INFINITY);
                    }
                    q
                }
            };
            if let Some(q_arc) = lookup_or_promote_q_comb_slow(xy, q) {
                let ptr = cell.borrow_mut().insert(*xy, q_arc);
                // SAFETY: `Arc` was just inserted into `cell` and remains alive until return.
                Some(mul_add_signed_comb(u1, u2, g_table, &*ptr))
            } else {
                mul_add_cold_wnaf(u1, u2, g_table, q)
            }
        })?;

        if res.is_infinity() {
            return Some(false);
        }

        // Projective verification without final inversion:
        // affine x = X / Z^2 mod p  ==  r (or r + n when r < p - n).
        let z2 = fe_sqr(res.z);
        let r_mont = fe_to_mont(r);
        if res.x == fe_mul(r_mont, z2) {
            return Some(true);
        }
        if cmp_u256(&r, &P_MINUS_N) == core::cmp::Ordering::Less {
            let (rn0, c0) = adc_u64(r[0], N[0], 0);
            let (rn1, c1) = adc_u64(r[1], N[1], c0);
            let (rn2, c2) = adc_u64(r[2], N[2], c1);
            let (rn3, _) = adc_u64(r[3], N[3], c2);
            let rn_mont = fe_to_mont([rn0, rn1, rn2, rn3]);
            if res.x == fe_mul(rn_mont, z2) {
                return Some(true);
            }
        }
        Some(false)
    }
}

/// Full message SHA-256 + ECDSA P-256 verification on x86-64 ADX/BMI2.
///
/// # Safety
/// Caller must verify `has_fast_p256_isa()` is true.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "adx,bmi2")]
pub(crate) unsafe fn verify_uncompressed_fast(
    message: &[u8],
    signature: &[u8; 64],
    uncompressed_public_key: &[u8; 65],
) -> Option<bool> {
    let digest = Crypto::sha256(message);
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe { verify_prehash_uncompressed_fast(&digest, signature, uncompressed_public_key) }
}

/// Safe runtime-dispatched prehash ECDSA P-256 verification on x86-64 ADX/BMI2.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn try_verify_prehash_uncompressed_fast(
    digest: &[u8; 32],
    signature: &[u8; 64],
    uncompressed_public_key: &[u8; 65],
) -> Option<bool> {
    if has_fast_p256_isa() {
        // SAFETY: `has_fast_p256_isa()` verified `adx` and `bmi2`.
        unsafe { verify_prehash_uncompressed_fast(digest, signature, uncompressed_public_key) }
    } else {
        None
    }
}

/// Safe runtime-dispatched message SHA-256 + ECDSA P-256 verification on x86-64 ADX/BMI2.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn try_verify_uncompressed_fast(
    message: &[u8],
    signature: &[u8; 64],
    uncompressed_public_key: &[u8; 65],
) -> Option<bool> {
    if has_fast_p256_isa() {
        // SAFETY: `has_fast_p256_isa()` verified `adx` and `bmi2`.
        unsafe { verify_uncompressed_fast(message, signature, uncompressed_public_key) }
    } else {
        None
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::Secp256r1Crypto;

    #[test]
    fn fast_p256_matches_ring_cold_warm_and_edge_cases() {
        if !has_fast_p256_isa() {
            return;
        }
        // 1. Test 20 distinct keys across cold (1st hit), promotion (2nd hit), and warm (3rd+ hit)
        //    plus mutated signatures (bit flips) and high-S signatures (`n - s`).
        for k_idx in 1u8..=20 {
            let mut priv_key = [0u8; 32];
            priv_key[31] = k_idx;
            priv_key[15] = k_idx.wrapping_mul(37);
            priv_key[0] = 0x11;
            let pub_comp = Secp256r1Crypto::derive_public_key(&priv_key).expect("pubkey");
            let uncomp = Secp256r1Crypto::decompress_uncompressed(&pub_comp).expect("uncomp");

            for m_idx in 0u32..8 {
                let msg = format!("neo-rs-fast-p256-test-{k_idx}-{m_idx}");
                let sig = Secp256r1Crypto::sign(msg.as_bytes(), &priv_key).expect("sign");

                let ring_key = ring::signature::UnparsedPublicKey::new(
                    &ring::signature::ECDSA_P256_SHA256_FIXED,
                    &uncomp,
                );
                let ring_ok = ring_key.verify(msg.as_bytes(), &sig).is_ok();
                // SAFETY: `has_fast_p256_isa()` checked above.
                let fast_ok = unsafe { verify_uncompressed_fast(msg.as_bytes(), &sig, &uncomp) };
                assert_eq!(
                    fast_ok,
                    Some(ring_ok),
                    "valid sig mismatch k={k_idx} m={m_idx}"
                );
                assert!(ring_ok);

                // High-S malleated signature (`s' = n - s`) is valid in ECDSA and accepted by ring & C#.
                let s_limbs = from_be_bytes_32(&sig[32..]);
                let high_s = scalar_sub_n([0; 4], s_limbs);
                let mut high_sig = sig;
                high_sig[32..40].copy_from_slice(&high_s[3].to_be_bytes());
                high_sig[40..48].copy_from_slice(&high_s[2].to_be_bytes());
                high_sig[48..56].copy_from_slice(&high_s[1].to_be_bytes());
                high_sig[56..64].copy_from_slice(&high_s[0].to_be_bytes());
                let ring_high = ring_key.verify(msg.as_bytes(), &high_sig).is_ok();
                // SAFETY: `has_fast_p256_isa()` checked at top of test.
                let fast_high =
                    unsafe { verify_uncompressed_fast(msg.as_bytes(), &high_sig, &uncomp) };
                assert_eq!(
                    fast_high,
                    Some(ring_high),
                    "high-S mismatch k={k_idx} m={m_idx}"
                );
                assert!(ring_high);

                // Bit-flipped message and signature must both reject.
                let mut bad_sig = sig;
                bad_sig[(m_idx as usize) % 64] ^= 1 << (m_idx % 8);
                let ring_bad = ring_key.verify(msg.as_bytes(), &bad_sig).is_ok();
                // SAFETY: `has_fast_p256_isa()` checked at top of test.
                let fast_bad =
                    unsafe { verify_uncompressed_fast(msg.as_bytes(), &bad_sig, &uncomp) };
                assert_eq!(
                    fast_bad,
                    Some(ring_bad),
                    "bad sig mismatch k={k_idx} m={m_idx}"
                );
                assert!(!ring_bad);

                let mut bad_msg = msg.into_bytes();
                bad_msg[0] ^= 0x01;
                // SAFETY: `has_fast_p256_isa()` checked at top of test.
                let fast_bad_msg = unsafe { verify_uncompressed_fast(&bad_msg, &sig, &uncomp) };
                assert_eq!(fast_bad_msg, Some(false));
            }
        }

        // 1b. Reject off-curve points (including `(0, 0)` and forged off-curve `Q = R - u1*G`).
        {
            let mut zero_pk = [0u8; 65];
            zero_pk[0] = 0x04;
            let mut sig = [0u8; 64];
            sig[31] = 1;
            sig[63] = 1;
            // SAFETY: `has_fast_p256_isa()` checked at top of test.
            let zero_res = unsafe { verify_uncompressed_fast(b"off-curve-zero", &sig, &zero_pk) };
            assert_eq!(zero_res, Some(false));
            // Perturb `y` on generator `G` so `(Gx, Gy + 1)` is strictly off-curve.
            let mut off_curve_pk = [0u8; 65];
            off_curve_pk[0] = 0x04;
            let gx_bytes = [
                0x6b, 0x17, 0xd1, 0xf2, 0xe1, 0x2c, 0x42, 0x47, 0xf8, 0xbc, 0xe6, 0xe5, 0x63, 0xa4,
                0x40, 0xf2, 0x77, 0x03, 0x7d, 0x81, 0x2d, 0xeb, 0x33, 0xa0, 0xf4, 0xa1, 0x39, 0x45,
                0xd8, 0x98, 0xc2, 0x96,
            ];
            let mut gy_bytes = [
                0x4f, 0xe3, 0x42, 0xe2, 0xfe, 0x1a, 0x7f, 0x9b, 0x8e, 0xe7, 0xeb, 0x4a, 0x7c, 0x0f,
                0x9e, 0x16, 0x2b, 0xce, 0x33, 0x57, 0x6b, 0x31, 0x5e, 0xce, 0xcb, 0xb6, 0x40, 0x68,
                0x37, 0xbf, 0x51, 0xf5,
            ];
            gy_bytes[31] ^= 0x01;
            off_curve_pk[1..33].copy_from_slice(&gx_bytes);
            off_curve_pk[33..65].copy_from_slice(&gy_bytes);
            // SAFETY: `has_fast_p256_isa()` checked at top of test.
            let off_res = unsafe { verify_uncompressed_fast(b"off-curve-g", &sig, &off_curve_pk) };
            assert_eq!(off_res, Some(false));
        }

        // 2. Test field asm mul/sqr & scalar algebra identities directly.
        // SAFETY: `has_fast_p256_isa()` checked at top of test.
        unsafe {
            let one = Fe(P_ONE_MONT);
            let two = fe_double(one);
            let inv_two = fe_inv(two);
            assert_eq!(fe_mul(two, inv_two), one);

            // Cross-check `fe_sqr(x) == fe_mul(x, x)` across 200 pseudo-random field elements
            // including near-P boundary values.
            let mut x = Fe(GX_MONT);
            for _ in 0..200 {
                assert_eq!(fe_sqr(x), fe_mul(x, x), "fe_sqr != fe_mul");
                x = fe_add(fe_mul(x, Fe(GY_MONT)), one);
            }
            let p_minus_1 = fe_sub(Fe([0; 4]), one);
            assert_eq!(fe_sqr(p_minus_1), one);
            assert_eq!(fe_mul(p_minus_1, p_minus_1), one);

            // Check scalar_inv_mont_mod_n for 2,000 scalars including edge/power-of-2 values.
            let mut cur = [1u64, 0, 0, 0];
            for step in 0..2000u64 {
                let s = match step {
                    0 => [1, 0, 0, 0],
                    1 => [N[0] - 1, N[1], N[2], N[3]],
                    2 => [N[0] - 2, N[1], N[2], N[3]],
                    3 => [2, 0, 0, 0],
                    4 => [0, 0, 1, 0],
                    5 => [0, 0, 0, 1u64 << 63],
                    6 => [0, 0, 0, 0xffff_fffe_ffff_ffff],
                    _ => {
                        cur[0] = cur[0]
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1);
                        cur[1] = cur[1]
                            .wrapping_mul(1_442_695_040_888_963_407)
                            .wrapping_add(step);
                        cur[2] ^= cur[0].rotate_left(17);
                        cur[3] = (cur[3].wrapping_add(step * 7)) & 0x7fff_ffff_ffff_ffff;
                        if is_zero_u256(&cur) {
                            [3, 0, 0, 0]
                        } else {
                            cur
                        }
                    }
                };
                let inv_mont = scalar_inv_mont_mod_n(s);
                let prod = scalar_mont_mul(s, inv_mont);
                assert_eq!(prod, [1, 0, 0, 0], "scalar_inv_mont failed at step={step}");
            }

            // 3. Test z == 0 (u1 == 0) edge case, both cold and warm.
            let zero_digest = [0u8; 32];
            let priv_key = [0x42u8; 32];
            let pub_comp = Secp256r1Crypto::derive_public_key(&priv_key).expect("pubkey");
            let uncomp = Secp256r1Crypto::decompress_uncompressed(&pub_comp).expect("uncomp");
            let sig_zero = Secp256r1Crypto::sign_prehash(&zero_digest, &priv_key).expect("sign");
            for _ in 0..3 {
                assert_eq!(
                    verify_prehash_uncompressed_fast(&zero_digest, &sig_zero, &uncomp),
                    Some(true),
                    "z == 0 (u1 == 0) signature must verify"
                );
            }
        }
    }
}
