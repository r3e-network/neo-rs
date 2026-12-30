#![allow(unsafe_code)]
//! 4-way SIMD AVX-IFMA (`vpmadd52luq`/`vpmadd52huq`) NIST P-256 ECDSA scalar
//! multiplication engine for x86-64 CPUs with `avx2 + avxifma + adx + bmi2`.
//!
//! Represents 4 independent `F_p` field elements in parallel 256-bit `ymm` lanes
//! using radix-2^52 Montgomery form (`R = 2^260 mod p`):
//! - Because `p = 2^256 - 2^224 + 2^192 + 2^96 - 1 ≡ -1 (mod 2^52)`, the
//!   Montgomery inverse is `(-p^{-1}) mod 2^52 == 1` (zero multiply for `m`),
//!   `p[0]` cancels `t0` with carry `(t0 >> 52) + m` (zero multiply for `p[0]`),
//!   and `p[2] == 0` (zero multiply for `p[2]`).
//! - Because `p < 2^256 = R / 16`, any product of inputs `< 4p` satisfies
//!   `(a*b + m*p) / 2^260 < 2p`, so `fe52_mul_4x` and `fe52_sqr_4x` need zero
//!   trailing conditional subtraction.
//! - Two-tier public-key Signed Comb (`d = 8`, byte-aligned PEXT, `B = 256`):
//!   - **Tier-2** (2nd–3rd hit, up to 64 keys): `c = 4, w = 8, d = 8` (`40 KiB`
//!     L1D-resident per key, ~60 µs build), computing all 4 sub-combs of `G` and
//!     `Q` simultaneously in 4 SIMD lanes (**7 `double_4x` + 15 `add_mixed_4x`**).
//!   - **Tier-1** (4th+ hit, top 4 hot keys such as validators/active senders):
//!     `c = 2, w = 16, d = 8`, packing `(G0, G1, Q0, Q1)` across the 4 SIMD lanes
//!     so `u1*G + u2*Q` completes in **only 7 `double_4x` + 7 `add_mixed_4x` =
//!     14 SIMD EC ops**, followed by 3 scalar Jacobian merges.
//! - Any exceptional lane (`Z ≡ 0`, `Y ≡ 0`, or `H ≡ 0 (mod p)`) is detected
//!   exactly across all 4 lanes via `vpcmpeqq + vpmovmskb` and falls back to the
//!   exact scalar ADX/BMI2 implementation in `p256_fast`.

use super::p256_fast::{
    AffPoint, BYTE_MASK_BASE, Fe, GX_MONT, GY_MONT, JacPoint, P, P_B_MONT, P_ONE_MONT,
    batch_to_affine, cmp_u256, encode_signed_comb_scalar_256, fe_add, fe_double, fe_mul, fe_sqr,
    fe_sub, fe_to_mont, fill_signed_comb_jac, from_be_bytes_32, is_zero_u256,
};
use core::arch::asm;
use core::arch::x86_64::*;
use parking_lot::RwLock;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};

const MASK52: u64 = (1u64 << 52) - 1;
const MASK48: u64 = (1u64 << 48) - 1;

/// NIST P-256 prime `p` in canonical radix-2^52 limbs (`p[2] == 0`, `(-p^-1) mod 2^52 == 1`).
const PL: [u64; 5] = [
    0x000f_ffff_ffff_ffff,
    0x0000_0fff_ffff_ffff,
    0x0000_0000_0000_0000,
    0x0000_0010_0000_0000,
    0x0000_ffff_ffff_0000,
];

/// Biased `1 * p` (`sum(P_FOLD[i] * 2^(52*i)) == p`) with `P_FOLD[1] >= 2^52`
/// and `P_FOLD[3] >= 2^52` so folding `q = v[4] >> 48` (for `q <= 255`) never
/// underflows any limb.
const P_FOLD: [u64; 5] = [
    0x000f_ffff_ffff_ffff,
    0x0010_0fff_ffff_ffff,
    0x000f_ffff_ffff_ffff,
    0x0010_000f_ffff_ffff,
    0x0000_ffff_fffe_ffff,
];

/// Biased `2 * p`: limbs `0..3 >= 2^52`, limb `4 > 1.94 * p[4]`. Safe for
/// subtracting any `fe52_mul_4x`/`fe52_sqr_4x` output (`< 1.89 * p`).
const B2P: [u64; 5] = [
    0x001f_ffff_ffff_fffe,
    0x0010_1fff_ffff_fffe,
    0x001f_ffff_ffff_ffff,
    0x0010_001f_ffff_fffe,
    0x0001_ffff_fffd_ffff,
];

/// Biased `3 * p`: limbs `0..3 >= 2^52`, limb `4 > 2.001 * p[4]`. Safe for
/// subtracting any `fold_to_2p_4x` output (`<= 2.0001 * p`).
const B3P: [u64; 5] = [
    0x001f_ffff_ffff_fffd,
    0x0010_2fff_ffff_fffe,
    0x001f_ffff_ffff_ffff,
    0x0010_002f_ffff_fffe,
    0x0002_ffff_fffc_ffff,
];

/// Biased `4 * p`: limbs `0..3 >= 2 * 2^52`, limb `4 > 2.52 * p[4]`. Safe for
/// subtracting two `fe52_mul_4x`/`fe52_sqr_4x` outputs (`gamma + delta`).
const B4P_2: [u64; 5] = [
    0x002f_ffff_ffff_fffc,
    0x0020_3fff_ffff_fffd,
    0x002f_ffff_ffff_fffe,
    0x0020_003f_ffff_fffd,
    0x0003_ffff_fffb_fffe,
];

/// Biased `5 * p`: limbs `0..3 >= 3 * 2^52`, limb `4 > 3.48 * p[4]`. Safe for
/// subtracting `hhh + 2*v` (`< 3.48 * p`, limbs `< 3 * 2^52`).
const B5P_3: [u64; 5] = [
    0x003f_ffff_ffff_fffb,
    0x0030_4fff_ffff_fffc,
    0x003f_ffff_ffff_fffd,
    0x0030_004f_ffff_fffc,
    0x0004_ffff_fffa_fffd,
];

/// `1 * 2^260 mod p` in canonical radix-2^52 limbs.
const ONE_R52: [u64; 5] = [
    0x0000_0000_0000_0010,
    0x000f_0000_0000_0000,
    0x000f_ffff_ffff_ffff,
    0x000f_feff_ffff_ffff,
    0x0000_0000_000f_ffff,
];

/// `2^256 mod p` in canonical radix-2^52 limbs: multiplying an `R52` element
/// `(x * 2^260 mod p)` by `K64L` via `fe52_mul_4x` yields `x * 2^256 mod p`
/// (exact `R64` Montgomery form used by `p256_fast::Fe`).
const K64L: [u64; 5] = [
    0x0000_0000_0000_0001,
    0x000f_f000_0000_0000,
    0x000f_ffff_ffff_ffff,
    0x000f_ffef_ffff_ffff,
    0x0000_0000_0000_ffff,
];

/// Returns `true` when the CPU supports 4-way VEX AVX-IFMA plus ADX/BMI2.
#[inline(always)]
pub(super) fn has_ifma_p256_isa() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("avxifma")
        && std::arch::is_x86_feature_detected!("adx")
        && std::arch::is_x86_feature_detected!("bmi2")
}

/// Affine point stored in canonical `[0, p)` radix-2^52 Montgomery coordinates (`80 B`).
#[derive(Clone, Copy)]
#[repr(C, align(16))]
struct AffPoint52 {
    x: [u64; 5],
    y: [u64; 5],
}

impl AffPoint52 {
    const ZERO: Self = Self {
        x: [0; 5],
        y: [0; 5],
    };
}

/// Four parallel `F_p` field elements in radix-2^52 Montgomery (`R = 2^260 mod p`).
#[derive(Clone, Copy)]
struct Fe52x4([__m256i; 5]);

/// Four parallel Jacobian points `(X, Y, Z)` in radix-2^52 Montgomery coordinates.
#[derive(Clone, Copy)]
struct Jac52x4 {
    x: Fe52x4,
    y: Fe52x4,
    z: Fe52x4,
}

/// Tier-1 Signed Comb (`c = 2, w = 16, d = 8`, `B = 256`, 2 * 32,768 * 80 B = 5 MiB).
struct CombTier1 {
    base: AffPoint,
    comb0: Box<[AffPoint52]>,
    comb1: Box<[AffPoint52]>,
}

/// Tier-2 Signed Comb (`c = 4, w = 8, d = 8`, `B = 256`, 4 * 128 * 80 B = 40 KiB L1D).
struct CombTier2 {
    base: AffPoint,
    combs: [[AffPoint52; 128]; 4],
}

enum IfmaQTable {
    Tier2(Box<CombTier2>),
    Tier1(Box<CombTier1>),
}

const MAX_IFMA_TIER2_KEYS: usize = 64;
const MAX_IFMA_TIER1_KEYS: usize = 8;
const MAX_IFMA_SEEN_KEYS: usize = 2048;
const TIER1_PROMOTE_HITS: u8 = 4;

/// Outcome of an AVX-IFMA scalar multiplication attempt.
pub(super) enum IfmaOutcome {
    Done(JacPoint),
    InvalidPoint,
    ColdOneShot(AffPoint),
    Fallback(Option<AffPoint>),
}

struct IfmaQCache {
    seen_once: HashSet<[u8; 64]>,
    tier2: HashMap<[u8; 64], Arc<IfmaQTable>>,
    tier2_order: VecDeque<[u8; 64]>,
    tier1: HashMap<[u8; 64], Arc<IfmaQTable>>,
    tier1_order: VecDeque<[u8; 64]>,
}

fn ifma_q_cache() -> &'static RwLock<IfmaQCache> {
    static CACHE: OnceLock<RwLock<IfmaQCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        RwLock::new(IfmaQCache {
            seen_once: HashSet::with_capacity(64),
            tier2: HashMap::with_capacity(MAX_IFMA_TIER2_KEYS),
            tier2_order: VecDeque::with_capacity(MAX_IFMA_TIER2_KEYS),
            tier1: HashMap::with_capacity(MAX_IFMA_TIER1_KEYS),
            tier1_order: VecDeque::with_capacity(MAX_IFMA_TIER1_KEYS),
        })
    })
}

struct LocalIfmaQCache {
    slots: [Option<([u8; 64], Arc<IfmaQTable>, u8)>; 32],
}

impl LocalIfmaQCache {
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
    fn find_slot(&self, xy: &[u8; 64]) -> Option<usize> {
        let idx = Self::slot_index(xy);
        if let Some((k, _, _)) = &self.slots[idx]
            && k == xy
        {
            return Some(idx);
        }
        None
    }

    fn insert(&mut self, xy: [u8; 64], arc: Arc<IfmaQTable>, hits: u8) -> usize {
        let idx = Self::slot_index(&xy);
        self.slots[idx] = Some((xy, arc, hits));
        idx
    }
}

thread_local! {
    static LOCAL_IFMA_Q_CACHE: RefCell<LocalIfmaQCache> = const { RefCell::new(LocalIfmaQCache::new()) };
}

// --- Radix-2^64 <-> Radix-2^52 scalar conversion helpers ---

#[target_feature(enable = "adx,bmi2")]
#[inline]
unsafe fn fe_r64_to_r52(fe: Fe) -> [u64; 5] {
    // R52 = 2^260 = 16 * 2^256 = 16 * R64 (mod p); 4 doublings keep exact `[0, p)`.
    // SAFETY: Caller guarantees `adx,bmi2`.
    let scaled = unsafe { fe_double(fe_double(fe_double(fe_double(fe)))) };
    let [l0, l1, l2, l3] = scaled.0;
    [
        l0 & MASK52,
        ((l0 >> 52) | (l1 << 12)) & MASK52,
        ((l1 >> 40) | (l2 << 24)) & MASK52,
        ((l2 >> 28) | (l3 << 36)) & MASK52,
        l3 >> 16,
    ]
}

#[target_feature(enable = "adx,bmi2")]
#[inline]
unsafe fn aff_to_r52(pt: AffPoint) -> AffPoint52 {
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
        AffPoint52 {
            x: fe_r64_to_r52(pt.x),
            y: fe_r64_to_r52(pt.y),
        }
    }
}

/// Converts a single normalized radix-2^52 value `< 2*p` (already multiplied by `K64L`
/// so it represents `x * 2^256 mod p`) to canonical `Fe` in `[0, p)`.
#[inline(always)]
fn r52_scaled_to_fe(limbs: [u64; 5]) -> Fe {
    let [a0, a1, a2, a3, a4] = limbs;
    let w0 = a0 | (a1 << 52);
    let w1 = (a1 >> 12) | (a2 << 40);
    let w2 = (a2 >> 24) | (a3 << 28);
    let w3 = (a3 >> 36) | (a4 << 16);
    let carry = a4 >> 48;
    let w = [w0, w1, w2, w3];
    if carry != 0 || cmp_u256(&w, &P) != core::cmp::Ordering::Less {
        let (d0, b0) = w0.overflowing_sub(P[0]);
        let (d1, b1a) = w1.overflowing_sub(P[1]);
        let (d1, b1b) = d1.overflowing_sub(u64::from(b0));
        let b1 = u64::from(b1a) + u64::from(b1b);
        let (d2, b2a) = w2.overflowing_sub(P[2]);
        let (d2, b2b) = d2.overflowing_sub(b1);
        let b2 = u64::from(b2a) + u64::from(b2b);
        let (d3, _) = w3.overflowing_sub(P[3]);
        let (d3, _) = d3.overflowing_sub(b2);
        Fe([d0, d1, d2, d3])
    } else {
        Fe(w)
    }
}

/// Canonical negation `p - y` for an affine table coordinate `0 < y < p`.
#[inline(always)]
fn neg_canonical_52(y: [u64; 5]) -> [u64; 5] {
    // Limb 0: `PL[0] == MASK52 >= y[0]`, so borrow out of limb 0 is always 0.
    let o0 = MASK52 - y[0];
    let mut out = [o0, 0, 0, 0, 0];
    let mut borrow = 0u64;
    let mut i = 1;
    while i < 5 {
        let sub = y[i] + borrow;
        if PL[i] >= sub {
            out[i] = PL[i] - sub;
            borrow = 0;
        } else {
            out[i] = (PL[i] + (1u64 << 52)) - sub;
            borrow = 1;
        }
        i += 1;
    }
    out
}

// --- 4-way VEX AVX-IFMA field arithmetic (`Fe52x4`) ---

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn madd52lo(mut acc: __m256i, a: __m256i, b: __m256i) -> __m256i {
    // SAFETY: Caller guarantees `avx2,avxifma`; pure register VEX AVX-IFMA instruction.
    unsafe {
        asm!(
            "{{vex}} vpmadd52luq {acc}, {a}, {b}",
            acc = inout(ymm_reg) acc,
            a = in(ymm_reg) a,
            b = in(ymm_reg) b,
            options(pure, nomem, nostack, preserves_flags),
        );
    }
    acc
}

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn madd52hi(mut acc: __m256i, a: __m256i, b: __m256i) -> __m256i {
    // SAFETY: Caller guarantees `avx2,avxifma`; pure register VEX AVX-IFMA instruction.
    unsafe {
        asm!(
            "{{vex}} vpmadd52huq {acc}, {a}, {b}",
            acc = inout(ymm_reg) acc,
            a = in(ymm_reg) a,
            b = in(ymm_reg) b,
            options(pure, nomem, nostack, preserves_flags),
        );
    }
    acc
}

#[target_feature(enable = "avx2,avxifma")]
#[inline]
fn set1(v: u64) -> __m256i {
    _mm256_set1_epi64x(v as i64)
}

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn pack_4_fe52(l0: &[u64; 5], l1: &[u64; 5], l2: &[u64; 5], l3: &[u64; 5]) -> Fe52x4 {
    Fe52x4([
        _mm256_set_epi64x(l3[0] as i64, l2[0] as i64, l1[0] as i64, l0[0] as i64),
        _mm256_set_epi64x(l3[1] as i64, l2[1] as i64, l1[1] as i64, l0[1] as i64),
        _mm256_set_epi64x(l3[2] as i64, l2[2] as i64, l1[2] as i64, l0[2] as i64),
        _mm256_set_epi64x(l3[3] as i64, l2[3] as i64, l1[3] as i64, l0[3] as i64),
        _mm256_set_epi64x(l3[4] as i64, l2[4] as i64, l1[4] as i64, l0[4] as i64),
    ])
}

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn norm_only_4x(v: [__m256i; 5]) -> Fe52x4 {
    let m52 = set1(MASK52);
    let o0 = _mm256_and_si256(v[0], m52);
    let c0 = _mm256_srli_epi64::<52>(v[0]);
    let s1 = _mm256_add_epi64(v[1], c0);
    let o1 = _mm256_and_si256(s1, m52);
    let c1 = _mm256_srli_epi64::<52>(s1);
    let s2 = _mm256_add_epi64(v[2], c1);
    let o2 = _mm256_and_si256(s2, m52);
    let c2 = _mm256_srli_epi64::<52>(s2);
    let s3 = _mm256_add_epi64(v[3], c2);
    let o3 = _mm256_and_si256(s3, m52);
    let c3 = _mm256_srli_epi64::<52>(s3);
    let o4 = _mm256_add_epi64(v[4], c3);
    Fe52x4([o0, o1, o2, o3, o4])
}

/// Folds any non-negative 5-limb value `< 15*p` down to `<= 2.0001*p` with all
/// limbs normalized in `[0, 2^52)` and zero branches.
#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn fold_to_2p_4x(v: [__m256i; 5]) -> Fe52x4 {
    let m52 = set1(MASK52);
    let m48 = set1(MASK48);
    // SAFETY: Caller guarantees `avx2,avxifma`.
    let l = unsafe { norm_only_4x(v) };

    let q = _mm256_srli_epi64::<48>(l.0[4]);
    let l4_lo = _mm256_and_si256(l.0[4], m48);

    let r0 = _mm256_add_epi64(_mm256_add_epi64(l.0[0], set1(P_FOLD[0])), q);
    let r1 = _mm256_sub_epi64(
        _mm256_add_epi64(l.0[1], set1(P_FOLD[1])),
        _mm256_slli_epi64::<44>(q),
    );
    let r2 = _mm256_add_epi64(l.0[2], set1(P_FOLD[2]));
    let r3 = _mm256_sub_epi64(
        _mm256_add_epi64(l.0[3], set1(P_FOLD[3])),
        _mm256_slli_epi64::<36>(q),
    );
    let r4 = _mm256_add_epi64(
        _mm256_add_epi64(l4_lo, set1(P_FOLD[4])),
        _mm256_slli_epi64::<16>(q),
    );

    let o0 = _mm256_and_si256(r0, m52);
    let d0 = _mm256_srli_epi64::<52>(r0);
    let u1 = _mm256_add_epi64(r1, d0);
    let o1 = _mm256_and_si256(u1, m52);
    let d1 = _mm256_srli_epi64::<52>(u1);
    let u2 = _mm256_add_epi64(r2, d1);
    let o2 = _mm256_and_si256(u2, m52);
    let d2 = _mm256_srli_epi64::<52>(u2);
    let u3 = _mm256_add_epi64(r3, d2);
    let o3 = _mm256_and_si256(u3, m52);
    let d3 = _mm256_srli_epi64::<52>(u3);
    let o4 = _mm256_add_epi64(r4, d3);
    Fe52x4([o0, o1, o2, o3, o4])
}

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn fe52_add_raw_4x(a: Fe52x4, b: Fe52x4) -> Fe52x4 {
    // SAFETY: Caller guarantees `avx2,avxifma`.
    unsafe {
        norm_only_4x([
            _mm256_add_epi64(a.0[0], b.0[0]),
            _mm256_add_epi64(a.0[1], b.0[1]),
            _mm256_add_epi64(a.0[2], b.0[2]),
            _mm256_add_epi64(a.0[3], b.0[3]),
            _mm256_add_epi64(a.0[4], b.0[4]),
        ])
    }
}

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn fe52_sub_b2p_raw_4x(a: Fe52x4, b: Fe52x4) -> Fe52x4 {
    // SAFETY: Caller guarantees `avx2,avxifma` and `b < 1.94*p` (e.g. from mul/sqr).
    unsafe {
        norm_only_4x([
            _mm256_sub_epi64(_mm256_add_epi64(a.0[0], set1(B2P[0])), b.0[0]),
            _mm256_sub_epi64(_mm256_add_epi64(a.0[1], set1(B2P[1])), b.0[1]),
            _mm256_sub_epi64(_mm256_add_epi64(a.0[2], set1(B2P[2])), b.0[2]),
            _mm256_sub_epi64(_mm256_add_epi64(a.0[3], set1(B2P[3])), b.0[3]),
            _mm256_sub_epi64(_mm256_add_epi64(a.0[4], set1(B2P[4])), b.0[4]),
        ])
    }
}

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn fe52_sub_b3p_fold_4x(a: Fe52x4, b: Fe52x4) -> Fe52x4 {
    // SAFETY: Caller guarantees `avx2,avxifma` and `b <= 2.001*p`.
    unsafe {
        fold_to_2p_4x([
            _mm256_sub_epi64(_mm256_add_epi64(a.0[0], set1(B3P[0])), b.0[0]),
            _mm256_sub_epi64(_mm256_add_epi64(a.0[1], set1(B3P[1])), b.0[1]),
            _mm256_sub_epi64(_mm256_add_epi64(a.0[2], set1(B3P[2])), b.0[2]),
            _mm256_sub_epi64(_mm256_add_epi64(a.0[3], set1(B3P[3])), b.0[3]),
            _mm256_sub_epi64(_mm256_add_epi64(a.0[4], set1(B3P[4])), b.0[4]),
        ])
    }
}

/// 4-way parallel Montgomery multiplication `a * b * 2^{-260} mod p`.
/// Accepts normalized inputs `< 4.1*p` (all limbs `< 2^52`) and returns
/// normalized outputs `< 2*p` without any trailing conditional subtraction.
#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn fe52_mul_4x(a: Fe52x4, b: Fe52x4) -> Fe52x4 {
    let m52 = set1(MASK52);
    let p1 = set1(PL[1]);
    let p3 = set1(PL[3]);
    let p4 = set1(PL[4]);
    let zero = _mm256_setzero_si256();
    let mut t0 = zero;
    let mut t1 = zero;
    let mut t2 = zero;
    let mut t3 = zero;
    let mut t4 = zero;
    let mut t5 = zero;

    macro_rules! cios_step {
        ($ai:expr) => {{
            let ai = $ai;
            // SAFETY: Caller guarantees `avx2,avxifma`.
            unsafe {
                t0 = madd52lo(t0, ai, b.0[0]);
                t1 = madd52hi(t1, ai, b.0[0]);
                t1 = madd52lo(t1, ai, b.0[1]);
                t2 = madd52hi(t2, ai, b.0[1]);
                t2 = madd52lo(t2, ai, b.0[2]);
                t3 = madd52hi(t3, ai, b.0[2]);
                t3 = madd52lo(t3, ai, b.0[3]);
                t4 = madd52hi(t4, ai, b.0[3]);
                t4 = madd52lo(t4, ai, b.0[4]);
                t5 = madd52hi(t5, ai, b.0[4]);

                let m = _mm256_and_si256(t0, m52);
                let carry0 = _mm256_add_epi64(_mm256_srli_epi64::<52>(t0), m);
                t1 = madd52lo(t1, m, p1);
                t2 = madd52hi(t2, m, p1);
                // PL[2] == 0
                t3 = madd52lo(t3, m, p3);
                t4 = madd52hi(t4, m, p3);
                t4 = madd52lo(t4, m, p4);
                t5 = madd52hi(t5, m, p4);

                t0 = _mm256_add_epi64(t1, carry0);
                t1 = t2;
                t2 = t3;
                t3 = t4;
                t4 = t5;
            }
        }};
    }

    cios_step!(a.0[0]);
    t5 = zero;
    cios_step!(a.0[1]);
    t5 = zero;
    cios_step!(a.0[2]);
    t5 = zero;
    cios_step!(a.0[3]);
    t5 = zero;
    cios_step!(a.0[4]);

    // SAFETY: Caller guarantees `avx2,avxifma`.
    unsafe { norm_only_4x([t0, t1, t2, t3, t4]) }
}

/// 4-way parallel Montgomery squaring `a^2 * 2^{-260} mod p` (60 `vpmadd52` ops).
#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn fe52_sqr_4x(a: Fe52x4) -> Fe52x4 {
    let m52 = set1(MASK52);
    let p1 = set1(PL[1]);
    let p3 = set1(PL[3]);
    let p4 = set1(PL[4]);
    let zero = _mm256_setzero_si256();

    // SAFETY: Caller guarantees `avx2,avxifma`.
    unsafe {
        let mut s1 = madd52lo(zero, a.0[0], a.0[1]);
        let mut s2 = madd52hi(zero, a.0[0], a.0[1]);
        s2 = madd52lo(s2, a.0[0], a.0[2]);
        let mut s3 = madd52hi(zero, a.0[0], a.0[2]);
        s3 = madd52lo(s3, a.0[0], a.0[3]);
        let mut s4 = madd52hi(zero, a.0[0], a.0[3]);
        s4 = madd52lo(s4, a.0[0], a.0[4]);
        let mut s5 = madd52hi(zero, a.0[0], a.0[4]);

        s3 = madd52lo(s3, a.0[1], a.0[2]);
        s4 = madd52hi(s4, a.0[1], a.0[2]);
        s4 = madd52lo(s4, a.0[1], a.0[3]);
        s5 = madd52hi(s5, a.0[1], a.0[3]);
        s5 = madd52lo(s5, a.0[1], a.0[4]);
        let mut s6 = madd52hi(zero, a.0[1], a.0[4]);

        s5 = madd52lo(s5, a.0[2], a.0[3]);
        s6 = madd52hi(s6, a.0[2], a.0[3]);
        s6 = madd52lo(s6, a.0[2], a.0[4]);
        let mut s7 = madd52hi(zero, a.0[2], a.0[4]);

        s7 = madd52lo(s7, a.0[3], a.0[4]);
        let mut s8 = madd52hi(zero, a.0[3], a.0[4]);

        s1 = _mm256_add_epi64(s1, s1);
        s2 = _mm256_add_epi64(s2, s2);
        s3 = _mm256_add_epi64(s3, s3);
        s4 = _mm256_add_epi64(s4, s4);
        s5 = _mm256_add_epi64(s5, s5);
        s6 = _mm256_add_epi64(s6, s6);
        s7 = _mm256_add_epi64(s7, s7);
        s8 = _mm256_add_epi64(s8, s8);

        let s0 = madd52lo(zero, a.0[0], a.0[0]);
        s1 = madd52hi(s1, a.0[0], a.0[0]);
        s2 = madd52lo(s2, a.0[1], a.0[1]);
        s3 = madd52hi(s3, a.0[1], a.0[1]);
        s4 = madd52lo(s4, a.0[2], a.0[2]);
        s5 = madd52hi(s5, a.0[2], a.0[2]);
        s6 = madd52lo(s6, a.0[3], a.0[3]);
        s7 = madd52hi(s7, a.0[3], a.0[3]);
        s8 = madd52lo(s8, a.0[4], a.0[4]);
        let mut s9 = madd52hi(zero, a.0[4], a.0[4]);

        macro_rules! red {
            ($x0:ident, $x1:ident, $x2:ident, $x3:ident, $x4:ident, $x5:ident) => {
                let m = _mm256_and_si256($x0, m52);
                let c = _mm256_add_epi64(_mm256_srli_epi64::<52>($x0), m);
                $x1 = _mm256_add_epi64($x1, c);
                $x1 = madd52lo($x1, m, p1);
                $x2 = madd52hi($x2, m, p1);
                $x3 = madd52lo($x3, m, p3);
                $x4 = madd52hi($x4, m, p3);
                $x4 = madd52lo($x4, m, p4);
                $x5 = madd52hi($x5, m, p4);
            };
        }
        red!(s0, s1, s2, s3, s4, s5);
        red!(s1, s2, s3, s4, s5, s6);
        red!(s2, s3, s4, s5, s6, s7);
        red!(s3, s4, s5, s6, s7, s8);
        red!(s4, s5, s6, s7, s8, s9);

        norm_only_4x([s5, s6, s7, s8, s9])
    }
}

/// Exact zero-mod-`p` check across all 4 lanes for a normalized `Fe52x4` strictly `< 2*p`
/// (i.e. `v ≡ 0 (mod p)` iff `v == 0` or `v == PL`).
#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn any_lane_zero_mod_p_2p(v: Fe52x4) -> bool {
    let zero = _mm256_setzero_si256();
    let z01 = _mm256_and_si256(
        _mm256_cmpeq_epi64(v.0[0], zero),
        _mm256_cmpeq_epi64(v.0[1], zero),
    );
    let z23 = _mm256_and_si256(
        _mm256_cmpeq_epi64(v.0[2], zero),
        _mm256_cmpeq_epi64(v.0[3], zero),
    );
    let is_zero = _mm256_and_si256(_mm256_and_si256(z01, z23), _mm256_cmpeq_epi64(v.0[4], zero));

    let p01 = _mm256_and_si256(
        _mm256_cmpeq_epi64(v.0[0], set1(PL[0])),
        _mm256_cmpeq_epi64(v.0[1], set1(PL[1])),
    );
    let p23 = _mm256_and_si256(
        _mm256_cmpeq_epi64(v.0[2], zero),
        _mm256_cmpeq_epi64(v.0[3], set1(PL[3])),
    );
    let is_p = _mm256_and_si256(
        _mm256_and_si256(p01, p23),
        _mm256_cmpeq_epi64(v.0[4], set1(PL[4])),
    );

    _mm256_movemask_epi8(_mm256_or_si256(is_zero, is_p)) != 0
}

// --- 4-way Jacobian point doubling (`dbl-2001-b`) and mixed add (`madd-2004-hmv`) ---

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn double_4x(p: Jac52x4) -> Option<Jac52x4> {
    // SAFETY: Caller guarantees `avx2,avxifma`.
    unsafe {
        let delta = fe52_sqr_4x(p.z); // < 1.26*p
        let gamma = fe52_sqr_4x(p.y); // < 1.26*p
        if any_lane_zero_mod_p_2p(delta) || any_lane_zero_mod_p_2p(gamma) {
            return None;
        }
        let beta = fe52_mul_4x(p.x, gamma); // < 1.16*p
        let x_minus_d = fe52_sub_b2p_raw_4x(p.x, delta); // < 4.01*p
        let x_plus_d = fe52_add_raw_4x(p.x, delta); // < 3.26*p
        let t = fe52_mul_4x(x_minus_d, x_plus_d); // < 1.82*p
        let alpha = fold_to_2p_4x([
            _mm256_add_epi64(t.0[0], _mm256_slli_epi64::<1>(t.0[0])),
            _mm256_add_epi64(t.0[1], _mm256_slli_epi64::<1>(t.0[1])),
            _mm256_add_epi64(t.0[2], _mm256_slli_epi64::<1>(t.0[2])),
            _mm256_add_epi64(t.0[3], _mm256_slli_epi64::<1>(t.0[3])),
            _mm256_add_epi64(t.0[4], _mm256_slli_epi64::<1>(t.0[4])),
        ]);
        let beta4 = fold_to_2p_4x([
            _mm256_slli_epi64::<2>(beta.0[0]),
            _mm256_slli_epi64::<2>(beta.0[1]),
            _mm256_slli_epi64::<2>(beta.0[2]),
            _mm256_slli_epi64::<2>(beta.0[3]),
            _mm256_slli_epi64::<2>(beta.0[4]),
        ]);
        let beta8 = fold_to_2p_4x([
            _mm256_slli_epi64::<3>(beta.0[0]),
            _mm256_slli_epi64::<3>(beta.0[1]),
            _mm256_slli_epi64::<3>(beta.0[2]),
            _mm256_slli_epi64::<3>(beta.0[3]),
            _mm256_slli_epi64::<3>(beta.0[4]),
        ]);
        let x3 = fe52_sub_b3p_fold_4x(fe52_sqr_4x(alpha), beta8);

        let y_plus_z = fe52_add_raw_4x(p.y, p.z);
        let yz2 = fe52_sqr_4x(y_plus_z);
        let z3 = fold_to_2p_4x([
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(yz2.0[0], set1(B4P_2[0])), gamma.0[0]),
                delta.0[0],
            ),
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(yz2.0[1], set1(B4P_2[1])), gamma.0[1]),
                delta.0[1],
            ),
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(yz2.0[2], set1(B4P_2[2])), gamma.0[2]),
                delta.0[2],
            ),
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(yz2.0[3], set1(B4P_2[3])), gamma.0[3]),
                delta.0[3],
            ),
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(yz2.0[4], set1(B4P_2[4])), gamma.0[4]),
                delta.0[4],
            ),
        ]);

        let gamma2 = fe52_sqr_4x(gamma);
        let gamma2_8 = fold_to_2p_4x([
            _mm256_slli_epi64::<3>(gamma2.0[0]),
            _mm256_slli_epi64::<3>(gamma2.0[1]),
            _mm256_slli_epi64::<3>(gamma2.0[2]),
            _mm256_slli_epi64::<3>(gamma2.0[3]),
            _mm256_slli_epi64::<3>(gamma2.0[4]),
        ]);
        let b4_minus_x3 = norm_only_4x([
            _mm256_sub_epi64(_mm256_add_epi64(beta4.0[0], set1(B3P[0])), x3.0[0]),
            _mm256_sub_epi64(_mm256_add_epi64(beta4.0[1], set1(B3P[1])), x3.0[1]),
            _mm256_sub_epi64(_mm256_add_epi64(beta4.0[2], set1(B3P[2])), x3.0[2]),
            _mm256_sub_epi64(_mm256_add_epi64(beta4.0[3], set1(B3P[3])), x3.0[3]),
            _mm256_sub_epi64(_mm256_add_epi64(beta4.0[4], set1(B3P[4])), x3.0[4]),
        ]);
        let y3 = fe52_sub_b3p_fold_4x(fe52_mul_4x(alpha, b4_minus_x3), gamma2_8);

        Some(Jac52x4 {
            x: x3,
            y: y3,
            z: z3,
        })
    }
}

#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn add_mixed_4x(p: Jac52x4, qx: Fe52x4, qy: Fe52x4) -> Option<Jac52x4> {
    // SAFETY: Caller guarantees `avx2,avxifma`.
    unsafe {
        let z1z1 = fe52_sqr_4x(p.z); // < 1.26*p
        if any_lane_zero_mod_p_2p(z1z1) {
            return None;
        }
        let u2 = fe52_mul_4x(qx, z1z1); // < 1.08*p
        let s2 = fe52_mul_4x(qy, fe52_mul_4x(p.z, z1z1)); // < 1.16*p
        let h = fe52_sub_b3p_fold_4x(u2, p.x); // <= 2.001*p
        let r = fe52_sub_b3p_fold_4x(s2, p.y); // <= 2.001*p
        let hh = fe52_sqr_4x(h); // < 1.26*p
        if any_lane_zero_mod_p_2p(hh) {
            // Exceptional case (`P == Q` or `P == -Q`) in some lane -> exact scalar fallback.
            return None;
        }
        let hhh = fe52_mul_4x(h, hh); // < 1.16*p
        let v = fe52_mul_4x(p.x, hh); // < 1.16*p
        let r2 = fe52_sqr_4x(r); // < 1.26*p
        let x3 = fold_to_2p_4x([
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(r2.0[0], set1(B5P_3[0])), hhh.0[0]),
                _mm256_slli_epi64::<1>(v.0[0]),
            ),
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(r2.0[1], set1(B5P_3[1])), hhh.0[1]),
                _mm256_slli_epi64::<1>(v.0[1]),
            ),
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(r2.0[2], set1(B5P_3[2])), hhh.0[2]),
                _mm256_slli_epi64::<1>(v.0[2]),
            ),
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(r2.0[3], set1(B5P_3[3])), hhh.0[3]),
                _mm256_slli_epi64::<1>(v.0[3]),
            ),
            _mm256_sub_epi64(
                _mm256_sub_epi64(_mm256_add_epi64(r2.0[4], set1(B5P_3[4])), hhh.0[4]),
                _mm256_slli_epi64::<1>(v.0[4]),
            ),
        ]);
        let v_minus_x3 = norm_only_4x([
            _mm256_sub_epi64(_mm256_add_epi64(v.0[0], set1(B3P[0])), x3.0[0]),
            _mm256_sub_epi64(_mm256_add_epi64(v.0[1], set1(B3P[1])), x3.0[1]),
            _mm256_sub_epi64(_mm256_add_epi64(v.0[2], set1(B3P[2])), x3.0[2]),
            _mm256_sub_epi64(_mm256_add_epi64(v.0[3], set1(B3P[3])), x3.0[3]),
            _mm256_sub_epi64(_mm256_add_epi64(v.0[4], set1(B3P[4])), x3.0[4]),
        ]);
        let y_hhh = fe52_mul_4x(p.y, hhh); // < 1.16*p
        let y3 = fold_to_2p_4x(fe52_sub_b2p_raw_4x(fe52_mul_4x(r, v_minus_x3), y_hhh).0);
        let z3 = fe52_mul_4x(p.z, h); // < 1.26*p

        Some(Jac52x4 {
            x: x3,
            y: y3,
            z: z3,
        })
    }
}

/// Extracts the 4 parallel `Jac52x4` lanes into 4 scalar `JacPoint`s in `R64`
/// Montgomery form (`Fe`) using one 4-way multiply by `K64L` per coordinate.
#[target_feature(enable = "avx2,avxifma")]
#[inline]
unsafe fn unpack_jac52x4_to_r64(p: Jac52x4) -> [JacPoint; 4] {
    // SAFETY: Caller guarantees `avx2,avxifma`.
    unsafe {
        let k64 = Fe52x4([
            set1(K64L[0]),
            set1(K64L[1]),
            set1(K64L[2]),
            set1(K64L[3]),
            set1(K64L[4]),
        ]);
        let xs = fe52_mul_4x(p.x, k64);
        let ys = fe52_mul_4x(p.y, k64);
        let zs = fe52_mul_4x(p.z, k64);

        let unpack = |v: Fe52x4| -> [Fe; 4] {
            let mut lanes = [[0u64; 5]; 4];
            for limb in 0..5 {
                let mut tmp = [0u64; 4];
                _mm256_storeu_si256(tmp.as_mut_ptr().cast(), v.0[limb]);
                lanes[0][limb] = tmp[0];
                lanes[1][limb] = tmp[1];
                lanes[2][limb] = tmp[2];
                lanes[3][limb] = tmp[3];
            }
            [
                r52_scaled_to_fe(lanes[0]),
                r52_scaled_to_fe(lanes[1]),
                r52_scaled_to_fe(lanes[2]),
                r52_scaled_to_fe(lanes[3]),
            ]
        };

        let fx = unpack(xs);
        let fy = unpack(ys);
        let fz = unpack(zs);
        [
            JacPoint {
                x: fx[0],
                y: fy[0],
                z: fz[0],
            },
            JacPoint {
                x: fx[1],
                y: fy[1],
                z: fz[1],
            },
            JacPoint {
                x: fx[2],
                y: fy[2],
                z: fz[2],
            },
            JacPoint {
                x: fx[3],
                y: fy[3],
                z: fz[3],
            },
        ]
    }
}

// --- Table construction (Tier-2 `c=4, w=8, d=8` and Tier-1 `c=2, w=16, d=8`) ---

#[target_feature(enable = "adx,bmi2")]
unsafe fn build_comb_tier2(base: AffPoint) -> Option<Box<CombTier2>> {
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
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
        let mut jac_all = vec![JacPoint::INFINITY; 512];
        for c in 0..4 {
            fill_signed_comb_jac(
                &teeth[c * 8..(c + 1) * 8],
                &mut jac_all[c * 128..(c + 1) * 128],
            );
        }
        let dummy = AffPoint {
            x: Fe([0; 4]),
            y: Fe([0; 4]),
        };
        let mut aff_all = vec![dummy; 512];
        if !batch_to_affine(&jac_all, &mut aff_all) {
            return None;
        }
        let mut out = Box::<CombTier2>::new_uninit();
        let ptr = out.as_mut_ptr();
        core::ptr::addr_of_mut!((*ptr).base).write(base);
        let combs_ptr = core::ptr::addr_of_mut!((*ptr).combs).cast::<[AffPoint52; 128]>();
        for c in 0..4 {
            let row_ptr = combs_ptr.add(c).cast::<AffPoint52>();
            for idx in 0..128 {
                row_ptr.add(idx).write(aff_to_r52(aff_all[c * 128 + idx]));
            }
        }
        Some(out.assume_init())
    }
}

#[target_feature(enable = "adx,bmi2")]
unsafe fn build_comb_tier1(base: AffPoint) -> Option<Box<CombTier1>> {
    // SAFETY: Caller guarantees `adx,bmi2`.
    unsafe {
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
        if !batch_to_affine(&jac_all, &mut aff_all) {
            return None;
        }
        let mut comb0 = vec![AffPoint52::ZERO; 32768].into_boxed_slice();
        let mut comb1 = vec![AffPoint52::ZERO; 32768].into_boxed_slice();
        for idx in 0..32768 {
            comb0[idx] = aff_to_r52(aff_all[idx]);
            comb1[idx] = aff_to_r52(aff_all[32768 + idx]);
        }
        Some(Box::new(CombTier1 { base, comb0, comb1 }))
    }
}

#[target_feature(enable = "adx,bmi2")]
unsafe fn generator_ifma_tier1() -> &'static CombTier1 {
    static G_T1: OnceLock<Box<CombTier1>> = OnceLock::new();
    G_T1.get_or_init(|| {
        let base = AffPoint {
            x: Fe(GX_MONT),
            y: Fe(GY_MONT),
        };
        // SAFETY: Caller guarantees `adx,bmi2`.
        unsafe { build_comb_tier1(base).expect("P-256 generator Tier-1 comb cannot fail") }
    })
}

#[target_feature(enable = "adx,bmi2")]
unsafe fn generator_ifma_tier2() -> &'static CombTier2 {
    static G_T2: OnceLock<Box<CombTier2>> = OnceLock::new();
    G_T2.get_or_init(|| {
        let base = AffPoint {
            x: Fe(GX_MONT),
            y: Fe(GY_MONT),
        };
        // SAFETY: Caller guarantees `adx,bmi2`.
        unsafe { build_comb_tier2(base).expect("P-256 generator Tier-2 comb cannot fail") }
    })
}

// --- 4-way SIMD Signed Comb execution (Tier-1: 14 ops, Tier-2: 22 ops) ---

/// Fetches a signed comb entry `(x, ±y)` in radix-2^52 Montgomery form.
///
/// # Safety
/// Caller must ensure `mask_low < table.len()`.
#[inline(always)]
unsafe fn fetch_signed_52(
    table: &[AffPoint52],
    bits: usize,
    mask_low: usize,
) -> ([u64; 5], [u64; 5]) {
    let top = bits > mask_low;
    let low = bits & mask_low;
    let idx = if top { low } else { low ^ mask_low };
    // SAFETY: Caller guarantees `mask_low < table.len()`, and `idx <= mask_low`.
    let pt = unsafe { *table.get_unchecked(idx) };
    let y = if top { pt.y } else { neg_canonical_52(pt.y) };
    (pt.x, y)
}

#[inline(always)]
unsafe fn prefetch_signed_52(table: &[AffPoint52], bits: usize, mask_low: usize) {
    let idx = if bits > mask_low {
        bits & mask_low
    } else {
        (bits & mask_low) ^ mask_low
    };
    // SAFETY: `idx <= mask_low < table.len()`.
    unsafe {
        let ptr = table.as_ptr().add(idx).cast::<i8>();
        _mm_prefetch(ptr, _MM_HINT_T0);
        _mm_prefetch(ptr.add(64), _MM_HINT_T0);
    }
}

/// 4-way Tier-1 execution: packs `(G0, G1, Q0, Q1)` across the 4 SIMD lanes.
/// **Only 7 `double_4x` + 7 `add_mixed_4x` = 14 SIMD EC ops** plus 3 scalar merges!
#[target_feature(enable = "avx2,avxifma,adx,bmi2")]
#[inline]
unsafe fn mul_add_ifma_tier1(
    u1: [u64; 4],
    u2: [u64; 4],
    g: &CombTier1,
    q: &CombTier1,
) -> Option<JacPoint> {
    let (cg, g_even) = encode_signed_comb_scalar_256(u1);
    let (cq, q_even) = encode_signed_comb_scalar_256(u2);

    // SAFETY: Caller guarantees `avx2,avxifma,adx,bmi2`.
    unsafe {
        let mut g0_idx = [0u16; 8];
        let mut g1_idx = [0u16; 8];
        let mut q0_idx = [0u16; 8];
        let mut q1_idx = [0u16; 8];
        for i in 0..8usize {
            let mask = BYTE_MASK_BASE << i;
            g0_idx[i] = (_pext_u64(cg[0], mask) | (_pext_u64(cg[1], mask) << 8)) as u16;
            g1_idx[i] = (_pext_u64(cg[2], mask) | (_pext_u64(cg[3], mask) << 8)) as u16;
            q0_idx[i] = (_pext_u64(cq[0], mask) | (_pext_u64(cq[1], mask) << 8)) as u16;
            q1_idx[i] = (_pext_u64(cq[2], mask) | (_pext_u64(cq[3], mask) << 8)) as u16;
        }

        // Prefetch iteration 7 and iteration 6 immediately.
        prefetch_signed_52(&g.comb0, g0_idx[7] as usize, 32767);
        prefetch_signed_52(&g.comb1, g1_idx[7] as usize, 32767);
        prefetch_signed_52(&q.comb0, q0_idx[7] as usize, 32767);
        prefetch_signed_52(&q.comb1, q1_idx[7] as usize, 32767);
        prefetch_signed_52(&g.comb0, g0_idx[6] as usize, 32767);
        prefetch_signed_52(&g.comb1, g1_idx[6] as usize, 32767);
        prefetch_signed_52(&q.comb0, q0_idx[6] as usize, 32767);
        prefetch_signed_52(&q.comb1, q1_idx[6] as usize, 32767);

        // Iteration 7 initializes all 4 lanes directly with `Z = 1` (0 EC ops!).
        let (gx0, gy0) = fetch_signed_52(&g.comb0, g0_idx[7] as usize, 32767);
        let (gx1, gy1) = fetch_signed_52(&g.comb1, g1_idx[7] as usize, 32767);
        let (qx0, qy0) = fetch_signed_52(&q.comb0, q0_idx[7] as usize, 32767);
        let (qx1, qy1) = fetch_signed_52(&q.comb1, q1_idx[7] as usize, 32767);

        let one_z = Fe52x4([
            set1(ONE_R52[0]),
            set1(ONE_R52[1]),
            set1(ONE_R52[2]),
            set1(ONE_R52[3]),
            set1(ONE_R52[4]),
        ]);
        let mut acc = Jac52x4 {
            x: pack_4_fe52(&gx0, &gx1, &qx0, &qx1),
            y: pack_4_fe52(&gy0, &gy1, &qy0, &qy1),
            z: one_z,
        };

        for i in (0..7usize).rev() {
            if i > 0 {
                prefetch_signed_52(&g.comb0, g0_idx[i - 1] as usize, 32767);
                prefetch_signed_52(&g.comb1, g1_idx[i - 1] as usize, 32767);
                prefetch_signed_52(&q.comb0, q0_idx[i - 1] as usize, 32767);
                prefetch_signed_52(&q.comb1, q1_idx[i - 1] as usize, 32767);
            }
            acc = double_4x(acc)?;
            let (gx0, gy0) = fetch_signed_52(&g.comb0, g0_idx[i] as usize, 32767);
            let (gx1, gy1) = fetch_signed_52(&g.comb1, g1_idx[i] as usize, 32767);
            let (qx0, qy0) = fetch_signed_52(&q.comb0, q0_idx[i] as usize, 32767);
            let (qx1, qy1) = fetch_signed_52(&q.comb1, q1_idx[i] as usize, 32767);
            let px = pack_4_fe52(&gx0, &gx1, &qx0, &qx1);
            let py = pack_4_fe52(&gy0, &gy1, &qy0, &qy1);
            acc = add_mixed_4x(acc, px, py)?;
        }

        let [p0, p1, p2, p3] = unpack_jac52x4_to_r64(acc);
        let mut sum = p0.add_jac(&p1).add_jac(&p2.add_jac(&p3));
        if g_even {
            sum = sum.add_mixed(g.base.x, g.base.y);
        }
        if q_even {
            sum = sum.add_mixed(q.base.x, q.base.y);
        }
        Some(sum)
    }
}

/// 4-way Tier-2 execution (`40 KiB` L1D per key): lane `k ∈ 0..4` computes
/// `sum_{i=0..7} 2^i * (G_k[i] + Q_k[i])` (**7 `double_4x` + 15 `add_mixed_4x`**).
#[target_feature(enable = "avx2,avxifma,adx,bmi2")]
#[inline]
unsafe fn mul_add_ifma_tier2(
    u1: [u64; 4],
    u2: [u64; 4],
    g: &CombTier2,
    q: &CombTier2,
) -> Option<JacPoint> {
    let (cg, g_even) = encode_signed_comb_scalar_256(u1);
    let (cq, q_even) = encode_signed_comb_scalar_256(u2);

    // SAFETY: Caller guarantees `avx2,avxifma,adx,bmi2`.
    unsafe {
        let mask7 = BYTE_MASK_BASE << 7;
        let (gx0, gy0) = fetch_signed_52(&g.combs[0], _pext_u64(cg[0], mask7) as usize, 127);
        let (gx1, gy1) = fetch_signed_52(&g.combs[1], _pext_u64(cg[1], mask7) as usize, 127);
        let (gx2, gy2) = fetch_signed_52(&g.combs[2], _pext_u64(cg[2], mask7) as usize, 127);
        let (gx3, gy3) = fetch_signed_52(&g.combs[3], _pext_u64(cg[3], mask7) as usize, 127);

        let one_z = Fe52x4([
            set1(ONE_R52[0]),
            set1(ONE_R52[1]),
            set1(ONE_R52[2]),
            set1(ONE_R52[3]),
            set1(ONE_R52[4]),
        ]);
        let mut acc = Jac52x4 {
            x: pack_4_fe52(&gx0, &gx1, &gx2, &gx3),
            y: pack_4_fe52(&gy0, &gy1, &gy2, &gy3),
            z: one_z,
        };

        let (qx0, qy0) = fetch_signed_52(&q.combs[0], _pext_u64(cq[0], mask7) as usize, 127);
        let (qx1, qy1) = fetch_signed_52(&q.combs[1], _pext_u64(cq[1], mask7) as usize, 127);
        let (qx2, qy2) = fetch_signed_52(&q.combs[2], _pext_u64(cq[2], mask7) as usize, 127);
        let (qx3, qy3) = fetch_signed_52(&q.combs[3], _pext_u64(cq[3], mask7) as usize, 127);
        acc = add_mixed_4x(
            acc,
            pack_4_fe52(&qx0, &qx1, &qx2, &qx3),
            pack_4_fe52(&qy0, &qy1, &qy2, &qy3),
        )?;

        for i in (0..7usize).rev() {
            let mask = BYTE_MASK_BASE << i;
            acc = double_4x(acc)?;

            let (gx0, gy0) = fetch_signed_52(&g.combs[0], _pext_u64(cg[0], mask) as usize, 127);
            let (gx1, gy1) = fetch_signed_52(&g.combs[1], _pext_u64(cg[1], mask) as usize, 127);
            let (gx2, gy2) = fetch_signed_52(&g.combs[2], _pext_u64(cg[2], mask) as usize, 127);
            let (gx3, gy3) = fetch_signed_52(&g.combs[3], _pext_u64(cg[3], mask) as usize, 127);
            acc = add_mixed_4x(
                acc,
                pack_4_fe52(&gx0, &gx1, &gx2, &gx3),
                pack_4_fe52(&gy0, &gy1, &gy2, &gy3),
            )?;

            let (qx0, qy0) = fetch_signed_52(&q.combs[0], _pext_u64(cq[0], mask) as usize, 127);
            let (qx1, qy1) = fetch_signed_52(&q.combs[1], _pext_u64(cq[1], mask) as usize, 127);
            let (qx2, qy2) = fetch_signed_52(&q.combs[2], _pext_u64(cq[2], mask) as usize, 127);
            let (qx3, qy3) = fetch_signed_52(&q.combs[3], _pext_u64(cq[3], mask) as usize, 127);
            acc = add_mixed_4x(
                acc,
                pack_4_fe52(&qx0, &qx1, &qx2, &qx3),
                pack_4_fe52(&qy0, &qy1, &qy2, &qy3),
            )?;
        }

        let [p0, p1, p2, p3] = unpack_jac52x4_to_r64(acc);
        let mut sum = p0.add_jac(&p1).add_jac(&p2.add_jac(&p3));
        if g_even {
            sum = sum.add_mixed(g.base.x, g.base.y);
        }
        if q_even {
            sum = sum.add_mixed(q.base.x, q.base.y);
        }
        Some(sum)
    }
}

#[target_feature(enable = "adx,bmi2")]
#[cold]
unsafe fn lookup_or_promote_tier2_slow(xy: &[u8; 64], q: AffPoint) -> Option<Arc<IfmaQTable>> {
    {
        let guard = ifma_q_cache().read();
        if let Some(t) = guard.tier1.get(xy) {
            return Some(Arc::clone(t));
        }
        if let Some(t) = guard.tier2.get(xy) {
            return Some(Arc::clone(t));
        }
        if !guard.seen_once.contains(xy) {
            drop(guard);
            let mut w = ifma_q_cache().write();
            if let Some(t) = w.tier1.get(xy) {
                return Some(Arc::clone(t));
            }
            if let Some(t) = w.tier2.get(xy) {
                return Some(Arc::clone(t));
            }
            if w.seen_once.len() >= MAX_IFMA_SEEN_KEYS {
                w.seen_once.clear();
            }
            w.seen_once.insert(*xy);
            return None;
        }
    }
    // SAFETY: Caller guarantees `adx,bmi2`.
    let table = Arc::new(IfmaQTable::Tier2(unsafe { build_comb_tier2(q)? }));
    let mut w = ifma_q_cache().write();
    if let Some(t) = w.tier1.get(xy) {
        return Some(Arc::clone(t));
    }
    if let Some(t) = w.tier2.get(xy) {
        return Some(Arc::clone(t));
    }
    while w.tier2.len() >= MAX_IFMA_TIER2_KEYS {
        if let Some(old) = w.tier2_order.pop_front() {
            w.tier2.remove(&old);
        } else {
            w.tier2.clear();
            break;
        }
    }
    w.seen_once.remove(xy);
    w.tier2_order.push_back(*xy);
    w.tier2.insert(*xy, Arc::clone(&table));
    Some(table)
}

#[target_feature(enable = "adx,bmi2")]
#[cold]
unsafe fn promote_tier1_slow(xy: &[u8; 64], base: AffPoint) -> Option<Arc<IfmaQTable>> {
    {
        let guard = ifma_q_cache().read();
        if let Some(t) = guard.tier1.get(xy) {
            return Some(Arc::clone(t));
        }
    }
    // SAFETY: Caller guarantees `adx,bmi2`.
    let table = Arc::new(IfmaQTable::Tier1(unsafe { build_comb_tier1(base)? }));
    let mut w = ifma_q_cache().write();
    if let Some(t) = w.tier1.get(xy) {
        return Some(Arc::clone(t));
    }
    while w.tier1.len() >= MAX_IFMA_TIER1_KEYS {
        if let Some(old) = w.tier1_order.pop_front() {
            w.tier1.remove(&old);
        } else {
            w.tier1.clear();
            break;
        }
    }
    w.tier1_order.push_back(*xy);
    w.tier1.insert(*xy, Arc::clone(&table));
    Some(table)
}

/// Entry point invoked by `p256_fast::verify_prehash_uncompressed_fast` when
/// `has_ifma_p256_isa()` is true.
///
/// # Safety
/// Caller must verify `has_ifma_p256_isa()` is true.
#[target_feature(enable = "avx2,avxifma,adx,bmi2")]
pub(super) unsafe fn try_mul_add_ifma(u1: [u64; 4], u2: [u64; 4], xy: &[u8; 64]) -> IfmaOutcome {
    if is_zero_u256(&u1) || is_zero_u256(&u2) {
        return IfmaOutcome::Fallback(None);
    }

    // SAFETY: Caller guarantees `avx2,avxifma,adx,bmi2`.
    unsafe {
        LOCAL_IFMA_Q_CACHE.with(|cell| -> IfmaOutcome {
            // Fast thread-local L1 front-cache lookup (zero RwLock / Arc atomic RMW).
            let mut promote_base: Option<AffPoint> = None;
            {
                let mut cache = cell.borrow_mut();
                if let Some(slot_idx) = cache.find_slot(xy)
                    && let Some((_, arc, hits)) = cache.slots[slot_idx].as_mut()
                {
                    match arc.as_ref() {
                        IfmaQTable::Tier1(q_t1) => {
                            let g_t1 = generator_ifma_tier1();
                            return match mul_add_ifma_tier1(u1, u2, g_t1, q_t1) {
                                Some(pt) => IfmaOutcome::Done(pt),
                                None => IfmaOutcome::Fallback(Some(q_t1.base)),
                            };
                        }
                        IfmaQTable::Tier2(q_t2) => {
                            *hits = hits.saturating_add(1);
                            if *hits < TIER1_PROMOTE_HITS {
                                let g_t2 = generator_ifma_tier2();
                                return match mul_add_ifma_tier2(u1, u2, g_t2, q_t2) {
                                    Some(pt) => IfmaOutcome::Done(pt),
                                    None => IfmaOutcome::Fallback(Some(q_t2.base)),
                                };
                            }
                            promote_base = Some(q_t2.base);
                        }
                    }
                }
            }

            if let Some(base) = promote_base {
                if let Some(t1_arc) = promote_tier1_slow(xy, base) {
                    let mut cache = cell.borrow_mut();
                    let slot_idx = cache.insert(*xy, t1_arc, TIER1_PROMOTE_HITS);
                    if let Some((_, arc, _)) = cache.slots[slot_idx].as_ref()
                        && let IfmaQTable::Tier1(q_t1) = arc.as_ref()
                    {
                        let g_t1 = generator_ifma_tier1();
                        return match mul_add_ifma_tier1(u1, u2, g_t1, q_t1) {
                            Some(pt) => IfmaOutcome::Done(pt),
                            None => IfmaOutcome::Fallback(Some(base)),
                        };
                    }
                }
                return IfmaOutcome::Fallback(Some(base));
            }

            // Thread-local miss: validate coordinate range and NIST P-256 curve equation
            // `y^2 == x^3 - 3x + b (mod p)` before looking up or populating any cache.
            let qx_raw = from_be_bytes_32(&xy[..32]);
            let qy_raw = from_be_bytes_32(&xy[32..]);
            if cmp_u256(&qx_raw, &P) != core::cmp::Ordering::Less
                || cmp_u256(&qy_raw, &P) != core::cmp::Ordering::Less
            {
                return IfmaOutcome::InvalidPoint;
            }
            let q = AffPoint {
                x: fe_to_mont(qx_raw),
                y: fe_to_mont(qy_raw),
            };
            let y2 = fe_sqr(q.y);
            let x3 = fe_mul(fe_sqr(q.x), q.x);
            let three_x = fe_add(fe_double(q.x), q.x);
            let rhs = fe_add(fe_sub(x3, three_x), Fe(P_B_MONT));
            if y2 != rhs {
                return IfmaOutcome::InvalidPoint;
            }

            let Some(arc) = lookup_or_promote_tier2_slow(xy, q) else {
                return IfmaOutcome::ColdOneShot(q);
            };
            let mut cache = cell.borrow_mut();
            let slot_idx = cache.insert(*xy, arc, 1);
            let Some((_, table_arc, _)) = cache.slots[slot_idx].as_ref() else {
                return IfmaOutcome::Fallback(Some(q));
            };
            let res = match table_arc.as_ref() {
                IfmaQTable::Tier1(q_t1) => {
                    let g_t1 = generator_ifma_tier1();
                    mul_add_ifma_tier1(u1, u2, g_t1, q_t1)
                }
                IfmaQTable::Tier2(q_t2) => {
                    let g_t2 = generator_ifma_tier2();
                    mul_add_ifma_tier2(u1, u2, g_t2, q_t2)
                }
            };
            match res {
                Some(pt) => IfmaOutcome::Done(pt),
                None => IfmaOutcome::Fallback(Some(q)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::p256_fast::verify_uncompressed_fast;

    #[test]
    fn ifma_4way_matches_ring_across_tier2_tier1_and_invalid_cases() {
        if !has_ifma_p256_isa() {
            return;
        }
        use p256::ecdsa::{Signature, SigningKey, signature::hazmat::PrehashSigner};
        use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};

        for k_idx in 1u8..=4 {
            let mut sk_bytes = [0u8; 32];
            sk_bytes[31] = k_idx * 17 + 5;
            sk_bytes[15] = k_idx * 29 + 11;
            let sk = SigningKey::from_bytes(&sk_bytes.into()).expect("valid key");
            let vk_point = sk.verifying_key().to_sec1_point(false);
            let uncomp: [u8; 65] = vk_point.as_bytes().try_into().expect("65 bytes");
            let ring_key = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &uncomp);

            // 10 messages per key exercises:
            //   hit 1 (cold wNAF) -> hits 2..4 (Tier-2 4-way AVX-IFMA)
            //   -> hits 5..10 (Tier-1 4-way AVX-IFMA 14 SIMD ops).
            for m_idx in 0u32..10 {
                let msg = format!("ifma-p256-test-{k_idx}-{m_idx}");
                let digest = crate::Crypto::sha256(msg.as_bytes());
                let sig_obj: Signature = sk.sign_prehash(&digest).expect("sign");
                let sig: [u8; 64] = sig_obj.to_bytes().into();

                let ring_ok = ring_key.verify(msg.as_bytes(), &sig).is_ok();
                // SAFETY: `has_ifma_p256_isa()` implies `adx,bmi2`.
                let fast_ok = unsafe { verify_uncompressed_fast(msg.as_bytes(), &sig, &uncomp) };
                assert_eq!(fast_ok, Some(ring_ok), "valid mismatch k={k_idx} m={m_idx}");
                assert!(ring_ok);

                let mut bad_sig = sig;
                bad_sig[(m_idx as usize) % 64] ^= 1 << (m_idx % 8);
                // SAFETY: `has_ifma_p256_isa()` implies `adx,bmi2`.
                let fast_bad =
                    unsafe { verify_uncompressed_fast(msg.as_bytes(), &bad_sig, &uncomp) };
                assert_eq!(fast_bad, Some(false), "bad sig k={k_idx} m={m_idx}");
            }
        }
    }
}
