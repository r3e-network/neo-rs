//! Pure-Rust SQIsign-I (`p324_3`) detached signature verification matching Neo `v3.11.6`
//! (`Neo.Cryptography.PostQuantum.SqiSignI`).
//!
//! Restricted to direct basis hints (`public_key[82] >= 2`, `signature[198] >= 2`,
//! `signature[199] >= 2`), which is a Neo `HF_Iara` consensus rule.

use core::cmp::Ordering;
use core::ops::{Add, Neg, Sub};
use sha3::Shake256;
use sha3::digest::{ExtendableOutput, Update, XofReader};
use subtle::ConstantTimeEq;

const RESPONSE_BITS: usize = 196;
const FIELD_BYTES: usize = 41;
const CURVE_BYTES: usize = 2 * FIELD_BYTES;
const SCALAR_BYTES: usize = 25;
const CHALLENGE_BYTES: usize = 16;
const CHALLENGE_ORDER_BITS: usize = 8 * CHALLENGE_BYTES + 2;
const BASIS_ORDER_BITS: usize = RESPONSE_BITS + 2;

/// Length of an SQIsign-I (`p324_3`) public key (`82 B curve + 1 B hint = 83 B`).
pub const SQISIGN_I_PUBLIC_KEY_LEN: usize = CURVE_BYTES + 1;
/// Length of an SQIsign-I (`p324_3`) detached signature (`200 B`).
pub const SQISIGN_I_SIGNATURE_LEN: usize = 200;

// ---------------------------------------------------------------------------
// Fp arithmetic modulo p = 3 * 2^324 - 1 (6 x 55-bit limbs in Montgomery form)
// ---------------------------------------------------------------------------

const BITS: u32 = 55;
const MASK: u64 = (1u64 << BITS) - 1;
const K: u64 = 3u64 << (324 - 5 * BITS); // 3 * 2^49

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Fp([u64; 6]);

/// `R mod p = (2^330) mod (3 * 2^324 - 1)`:
/// Since `3 * 2^324 == 1 (mod p)`, `2^330 = 64 * 2^324 = (21 * 3 + 1) * 2^324 = 21 + 2^324 (mod p)`.
const FP_ONE: Fp = Fp([21, 0, 0, 0, 0, 1u64 << 49]);

/// `R^2 mod p` computed at compile time by squaring `R mod p` via 330 doublings of `FP_ONE`.
const fn compute_r2_mod_p() -> Fp {
    let mut cur = FP_ONE;
    let mut i = 0;
    while i < 330 {
        cur = fp_add(cur, cur);
        i += 1;
    }
    cur
}

const FP_R2: Fp = compute_r2_mod_p();

/// `(p + 1) / 4 = 3 * 2^322` in Montgomery form (`4^-1 mod p`).
const fn compute_quarter() -> Fp {
    // 3 * 2^322 = (3 << 47) * 2^(5*55)
    let raw = Fp([0, 0, 0, 0, 0, 3u64 << 47]);
    fp_mul(raw, FP_R2)
}

const FP_QUARTER: Fp = compute_quarter();

#[inline(always)]
const fn fp_normalize(x: Fp) -> Fp {
    let mut a = x.0[0];
    let mut b = x.0[1] + (a >> BITS);
    let mut c = x.0[2] + (b >> BITS);
    let mut d = x.0[3] + (c >> BITS);
    let mut e = x.0[4] + (d >> BITS);
    let mut f = x.0[5] + (e >> BITS);

    if f == K - 1 && (a & b & c & d & e & MASK) == MASK {
        return Fp([0; 6]);
    }
    let subtract = if f >= K { 1u64 } else { 0u64 };
    a = (a & MASK) + subtract;
    f -= subtract * K;
    if a > MASK {
        b = (b & MASK) + (a >> BITS);
        c = (c & MASK) + (b >> BITS);
        d = (d & MASK) + (c >> BITS);
        e = (e & MASK) + (d >> BITS);
        f += e >> BITS;
    }
    Fp([a & MASK, b & MASK, c & MASK, d & MASK, e & MASK, f])
}

#[inline(always)]
const fn fp_unreduced_sum(a: Fp, b: Fp) -> Fp {
    Fp([
        a.0[0] + b.0[0],
        a.0[1] + b.0[1],
        a.0[2] + b.0[2],
        a.0[3] + b.0[3],
        a.0[4] + b.0[4],
        a.0[5] + b.0[5],
    ])
}

#[inline(always)]
const fn fp_unreduced_diff(a: Fp, b: Fp) -> Fp {
    Fp([
        a.0[0] + MASK - b.0[0],
        a.0[1] + MASK - b.0[1],
        a.0[2] + MASK - b.0[2],
        a.0[3] + MASK - b.0[3],
        a.0[4] + MASK - b.0[4],
        a.0[5] + (K - 1) - b.0[5],
    ])
}

#[inline(always)]
const fn fp_add(a: Fp, b: Fp) -> Fp {
    fp_normalize(fp_unreduced_sum(a, b))
}

#[inline(always)]
const fn fp_sub(a: Fp, b: Fp) -> Fp {
    fp_normalize(fp_unreduced_diff(a, b))
}

#[inline(always)]
const fn big_mul(a: u64, b: u64) -> (u64, u64) {
    let prod = (a as u128) * (b as u128);
    (prod as u64, (prod >> 64) as u64)
}

#[inline(always)]
const fn fp_step(acc: Fp, a: Fp, b_limb: u64) -> Fp {
    let b = b_limb << 8;
    let (l0, h0) = big_mul(a.0[0], b);
    let (l1, h1) = big_mul(a.0[1], b);
    let (l2, h2) = big_mul(a.0[2], b);
    let (l3, h3) = big_mul(a.0[3], b);
    let (l4, h4) = big_mul(a.0[4], b);
    let (l5, h5) = big_mul(a.0[5], b);
    let t = acc.0[0] + (l0 >> 8);
    let triple = 3 * (t & MASK);
    Fp([
        acc.0[1] + (l1 >> 8) + (h0 << 1) + (t >> BITS),
        acc.0[2] + (l2 >> 8) + (h1 << 1),
        acc.0[3] + (l3 >> 8) + (h2 << 1),
        acc.0[4] + (l4 >> 8) + (h3 << 1),
        acc.0[5] + (l5 >> 8) + (h4 << 1) + ((triple & 63) << 49),
        (h5 << 1) + (triple >> 6),
    ])
}

#[inline]
const fn fp_mul(a: Fp, b: Fp) -> Fp {
    let t = fp_step(Fp([0; 6]), a, b.0[0]);
    let t = fp_step(t, a, b.0[1]);
    let t = fp_step(t, a, b.0[2]);
    let t = fp_step(t, a, b.0[3]);
    let t = fp_step(t, a, b.0[4]);
    let t = fp_step(t, a, b.0[5]);
    fp_normalize(t)
}

impl Fp {
    const ZERO: Self = Self([0; 6]);
    const ONE: Self = FP_ONE;

    #[inline]
    fn from_u64(v: u64) -> Self {
        fp_mul(Self([v & MASK, v >> BITS, 0, 0, 0, 0]), FP_R2)
    }

    #[inline]
    fn from_i32(v: i32) -> Self {
        if v >= 0 {
            Self::from_u64(v as u64)
        } else {
            fp_sub(Self::ZERO, Self::from_u64(v.unsigned_abs() as u64))
        }
    }

    /// Parses a canonical 41-byte little-endian integer `< p = 3 * 2^324 - 1`.
    fn from_le_bytes_canonical(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != FIELD_BYTES {
            return None;
        }
        // p in little-endian is [0xFF; 40] followed by 0x2F.
        if bytes[40] > 0x2F {
            return None;
        }
        if bytes[40] == 0x2F && bytes[..40].iter().all(|&b| b == 0xFF) {
            return None;
        }
        let mut w = [0u64; 6];
        for i in 0..5 {
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&bytes[i * 8..(i + 1) * 8]);
            w[i] = u64::from_le_bytes(chunk);
        }
        w[5] = u64::from(bytes[40]);

        // Unpack 64-bit words into 6 x 55-bit limbs.
        let l0 = w[0] & MASK;
        let l1 = ((w[0] >> 55) | (w[1] << 9)) & MASK;
        let l2 = ((w[1] >> 46) | (w[2] << 18)) & MASK;
        let l3 = ((w[2] >> 37) | (w[3] << 27)) & MASK;
        let l4 = ((w[3] >> 28) | (w[4] << 36)) & MASK;
        let l5 = (w[4] >> 19) | (w[5] << 45);
        Some(fp_mul(Self([l0, l1, l2, l3, l4, l5]), FP_R2))
    }

    #[inline]
    fn to_canonical(self) -> Self {
        fp_mul(self, Self([1, 0, 0, 0, 0, 0]))
    }

    fn to_le_bytes(self) -> [u8; FIELD_BYTES] {
        let n = self.to_canonical();
        let l = n.0;
        // Re-pack 6 x 55-bit limbs into 64-bit words (little-endian).
        let w0 = l[0] | (l[1] << 55);
        let w1 = (l[1] >> 9) | (l[2] << 46);
        let w2 = (l[2] >> 18) | (l[3] << 37);
        let w3 = (l[3] >> 27) | (l[4] << 28);
        let w4 = (l[4] >> 36) | (l[5] << 19);
        let w5 = (l[5] >> 45) as u8;
        let mut out = [0u8; FIELD_BYTES];
        out[0..8].copy_from_slice(&w0.to_le_bytes());
        out[8..16].copy_from_slice(&w1.to_le_bytes());
        out[16..24].copy_from_slice(&w2.to_le_bytes());
        out[24..32].copy_from_slice(&w3.to_le_bytes());
        out[32..40].copy_from_slice(&w4.to_le_bytes());
        out[40] = w5;
        out
    }

    fn cmp_value(self, other: Self) -> Ordering {
        let a = self.to_canonical();
        let b = other.to_canonical();
        for i in (0..6).rev() {
            match a.0[i].cmp(&b.0[i]) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        Ordering::Equal
    }

    #[inline]
    fn square_n(mut self, count: usize) -> Self {
        for _ in 0..count {
            self = fp_mul(self, self);
        }
        self
    }

    /// `x^((p-3)/4) = x^(3 * 2^322 - 1)` via fixed addition chain.
    fn pow_p_minus_3_over_4(self) -> Self {
        let mut t = fp_mul(fp_mul(self, self), self); // f(2)
        t = fp_mul(t.square_n(2), t); // f(4)
        t = fp_mul(fp_mul(t, t), self); // f(5)
        let mut k = 5usize;
        while k <= 80 {
            t = fp_mul(t.square_n(k), t);
            k *= 2;
        }
        t = fp_mul(fp_mul(t, t), self); // f(161)
        t = fp_mul(t.square_n(161), t); // f(322)
        let y = fp_mul(t, self);
        fp_mul(t, fp_mul(y, y))
    }
}

impl Add for Fp {
    type Output = Self;
    #[inline(always)]
    fn add(self, rhs: Self) -> Self {
        fp_add(self, rhs)
    }
}

impl Sub for Fp {
    type Output = Self;
    #[inline(always)]
    fn sub(self, rhs: Self) -> Self {
        fp_sub(self, rhs)
    }
}

impl core::ops::Mul for Fp {
    type Output = Self;
    #[inline(always)]
    fn mul(self, rhs: Self) -> Self {
        fp_mul(self, rhs)
    }
}

// ---------------------------------------------------------------------------
// Fp2 = Fp[i] / (i^2 + 1)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Fp2 {
    re: Fp,
    im: Fp,
}

impl Fp2 {
    const ZERO: Self = Self {
        re: Fp::ZERO,
        im: Fp::ZERO,
    };
    const ONE: Self = Self {
        re: Fp::ONE,
        im: Fp::ZERO,
    };
    const I: Self = Self {
        re: Fp::ZERO,
        im: Fp::ONE,
    };

    #[inline]
    fn two() -> Self {
        let t = Fp::ONE + Fp::ONE;
        Self {
            re: t,
            im: Fp::ZERO,
        }
    }

    #[inline]
    fn from_i32(n: i32) -> Self {
        Self {
            re: Fp::from_i32(n),
            im: Fp::ZERO,
        }
    }

    #[inline]
    fn is_zero(self) -> bool {
        self == Self::ZERO
    }

    #[inline]
    fn conjugate(self) -> Self {
        Self {
            re: self.re,
            im: Fp::ZERO - self.im,
        }
    }

    #[inline]
    fn square(self) -> Self {
        Self {
            re: fp_unreduced_sum(self.re, self.im) * fp_unreduced_diff(self.re, self.im),
            im: fp_unreduced_sum(self.re, self.re) * self.im,
        }
    }

    #[inline]
    fn norm(self) -> Fp {
        self.re * self.re + self.im * self.im
    }

    fn inverse(self) -> Self {
        let norm = self.norm();
        let inv_norm = norm.pow_p_minus_3_over_4().square_n(2) * norm;
        Self {
            re: self.re * inv_norm,
            im: Fp::ZERO - (self.im * inv_norm),
        }
    }

    fn is_square(self) -> bool {
        if self.is_zero() {
            return true;
        }
        let norm = self.norm();
        let t = norm.pow_p_minus_3_over_4();
        t * t * norm == Fp::ONE
    }

    fn try_sqrt(self) -> Option<Self> {
        let mut delta = self.re;
        if self.im != Fp::ZERO {
            let norm = self.norm();
            delta = (norm * norm * norm).square_n(322);
        }
        let sum = delta + self.re;
        let twice = sum + sum;
        let factor = twice.pow_p_minus_3_over_4();
        let x = sum * factor;
        let y = self.im * factor;
        let two_x = x + x;
        let root = if two_x * two_x == twice {
            Self { re: x, im: y }
        } else {
            Self {
                re: y,
                im: Fp::ZERO - x,
            }
        };
        if root.square() == self {
            Some(root)
        } else {
            None
        }
    }
}

impl Add for Fp2 {
    type Output = Self;
    #[inline(always)]
    fn add(self, rhs: Self) -> Self {
        Self {
            re: self.re + rhs.re,
            im: self.im + rhs.im,
        }
    }
}

impl Sub for Fp2 {
    type Output = Self;
    #[inline(always)]
    fn sub(self, rhs: Self) -> Self {
        Self {
            re: self.re - rhs.re,
            im: self.im - rhs.im,
        }
    }
}

impl Neg for Fp2 {
    type Output = Self;
    #[inline(always)]
    fn neg(self) -> Self {
        Self::ZERO - self
    }
}

impl core::ops::Mul for Fp2 {
    type Output = Self;
    #[inline]
    fn mul(self, rhs: Self) -> Self {
        let ac = self.re * rhs.re;
        let bd = self.im * rhs.im;
        let sum = fp_unreduced_sum(self.re, self.im) * fp_unreduced_sum(rhs.re, rhs.im);
        Self {
            re: ac - bd,
            im: sum - ac - bd,
        }
    }
}

// ---------------------------------------------------------------------------
// 256-bit stack unsigned scalar (handles 25-byte matrix scalars without heap)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Scalar([u64; 4]);

impl Scalar {
    const MID: Self = Self([0, 0, 0, 1u64 << (RESPONSE_BITS + 1 - 192)]); // 2^197
    const BOUND: Self = Self([0, 0, 0, 1u64 << (RESPONSE_BITS + 2 - 192)]); // 2^198

    fn from_25_le_bytes(bytes: &[u8]) -> Self {
        let mut w = [0u64; 4];
        for i in 0..3 {
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&bytes[i * 8..(i + 1) * 8]);
            w[i] = u64::from_le_bytes(chunk);
        }
        w[3] = u64::from(bytes[24]);
        Self(w)
    }

    #[inline]
    fn is_zero(self) -> bool {
        self.0 == [0; 4]
    }

    #[inline]
    fn is_one(self) -> bool {
        self.0 == [1, 0, 0, 0]
    }

    #[inline]
    fn is_even(self) -> bool {
        (self.0[0] & 1) == 0
    }

    #[inline]
    fn shl2(self) -> Self {
        Self([
            self.0[0] << 2,
            (self.0[1] << 2) | (self.0[0] >> 62),
            (self.0[2] << 2) | (self.0[1] >> 62),
            (self.0[3] << 2) | (self.0[2] >> 62),
        ])
    }

    #[inline]
    fn shr1(self) -> Self {
        Self([
            (self.0[0] >> 1) | (self.0[1] << 63),
            (self.0[1] >> 1) | (self.0[2] << 63),
            (self.0[2] >> 1) | (self.0[3] << 63),
            self.0[3] >> 1,
        ])
    }

    #[inline]
    fn sub_unchecked(self, rhs: Self) -> Self {
        let mut out = [0u64; 4];
        let mut borrow = 0u64;
        for i in 0..4 {
            let (d1, b1) = self.0[i].overflowing_sub(rhs.0[i]);
            let (d2, b2) = d1.overflowing_sub(borrow);
            out[i] = d2;
            borrow = u64::from(b1 || b2);
        }
        Self(out)
    }

    #[inline]
    fn bit_len(self) -> usize {
        for i in (0..4).rev() {
            if self.0[i] != 0 {
                return i * 64 + (64 - self.0[i].leading_zeros() as usize);
            }
        }
        0
    }

    #[inline]
    fn bit(self, idx: usize) -> bool {
        ((self.0[idx / 64] >> (idx % 64)) & 1) != 0
    }
}

impl Ord for Scalar {
    fn cmp(&self, other: &Self) -> Ordering {
        for i in (0..4).rev() {
            match self.0[i].cmp(&other.0[i]) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        Ordering::Equal
    }
}

impl PartialOrd for Scalar {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// ---------------------------------------------------------------------------
// Montgomery curves, bases, challenge 4-isogeny chain, Euclidean biscalar mul
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Point {
    x: Fp2,
    z: Fp2,
}

#[derive(Clone, Copy, Default)]
struct Basis {
    p: Point,
    q: Point,
    pmq: Point,
}

#[inline]
fn a24(a: Fp2) -> Fp2 {
    let sum = a + Fp2::two();
    Fp2 {
        re: sum.re * FP_QUARTER,
        im: sum.im * FP_QUARTER,
    }
}

#[inline]
fn is_two_torsion(p: Point, a: Fp2) -> bool {
    !p.z.is_zero() && (p.x.is_zero() || (p.x.square() + p.z.square() + a * p.x * p.z).is_zero())
}

#[inline]
fn ec_double(p: Point, a24_val: Fp2) -> Point {
    let plus = (p.x + p.z).square();
    let minus = (p.x - p.z).square();
    let d = plus - minus;
    Point {
        x: plus * minus,
        z: (minus + d * a24_val) * d,
    }
}

#[inline]
fn ec_double_n(mut p: Point, a24_val: Fp2, n: usize) -> Point {
    for _ in 0..n {
        p = ec_double(p, a24_val);
    }
    p
}

#[inline]
fn ec_add(p: Point, q: Point, diff: Point) -> Point {
    let u = (p.x + p.z) * (q.x - q.z);
    let v = (p.x - p.z) * (q.x + q.z);
    Point {
        x: (u + v).square() * diff.z,
        z: (u - v).square() * diff.x,
    }
}

fn has_challenge_order(p: Point, a24_val: Fp2) -> bool {
    let t = ec_double_n(p, a24_val, CHALLENGE_ORDER_BITS - 1);
    !t.z.is_zero() && ec_double(t, a24_val).z.is_zero()
}

// Fixed generators for the p324_3 base curve A = 0 (`e0_basis.c`).
const E0_PX_RE: [u8; FIELD_BYTES] = [
    0xd3, 0xc4, 0x7b, 0xf1, 0x7a, 0x9d, 0xd7, 0x32, 0xf5, 0x74, 0x7c, 0xb7, 0xad, 0x4b, 0x14, 0xd1,
    0xd9, 0x12, 0xfe, 0x3b, 0xd8, 0xb1, 0xef, 0x44, 0xe6, 0x45, 0xc8, 0x59, 0xef, 0xe1, 0xcc, 0xee,
    0xa9, 0x0a, 0xfd, 0x12, 0x8c, 0xac, 0x94, 0x57, 0x2f,
];
const E0_PX_IM: [u8; FIELD_BYTES] = [
    0x2e, 0x60, 0xba, 0x53, 0x87, 0x89, 0x69, 0x72, 0x39, 0x95, 0x8f, 0xd1, 0xca, 0x9c, 0x11, 0x00,
    0x47, 0x38, 0xde, 0xd2, 0x0f, 0xca, 0x8f, 0xa6, 0x73, 0x37, 0x8a, 0x2f, 0xa5, 0xe7, 0xd1, 0x2d,
    0xb6, 0x68, 0x1e, 0x96, 0x2a, 0xad, 0x13, 0x52, 0x1f,
];
const E0_QX_RE: [u8; FIELD_BYTES] = [
    0x5b, 0x38, 0xa6, 0xb1, 0x57, 0x22, 0x51, 0x79, 0x12, 0xf1, 0x4b, 0x9f, 0x01, 0x08, 0xa0, 0x84,
    0x34, 0x8a, 0x48, 0xca, 0x72, 0x06, 0x9e, 0x84, 0xb0, 0x28, 0x8c, 0xef, 0xb5, 0xed, 0x6a, 0x96,
    0x48, 0xaa, 0xa7, 0xaa, 0x70, 0xf7, 0x26, 0xff, 0x17,
];
const E0_QX_IM: [u8; FIELD_BYTES] = [
    0xbb, 0x36, 0x5b, 0x94, 0x95, 0x6d, 0xee, 0xcb, 0x6f, 0x92, 0x28, 0x22, 0xa6, 0x16, 0xd2, 0x90,
    0xac, 0x5f, 0x0c, 0x03, 0xd5, 0x4e, 0x02, 0xef, 0x2b, 0xa4, 0xc8, 0xa4, 0xa4, 0x9f, 0xe2, 0x17,
    0xbf, 0xd2, 0x7f, 0x56, 0xde, 0xc6, 0x0d, 0xa2, 0x1d,
];

fn try_basis(a: Fp2, hint: u8, bits: usize) -> Option<Basis> {
    let a24_val = a24(a);
    let (mut p, mut q) = if a.is_zero() {
        let p = Point {
            x: Fp2 {
                re: Fp::from_le_bytes_canonical(&E0_PX_RE)?,
                im: Fp::from_le_bytes_canonical(&E0_PX_IM)?,
            },
            z: Fp2::ONE,
        };
        let q = Point {
            x: Fp2 {
                re: Fp::from_le_bytes_canonical(&E0_QX_RE)?,
                im: Fp::from_le_bytes_canonical(&E0_QX_IM)?,
            },
            z: Fp2::ONE,
        };
        (p, q)
    } else {
        let n = i32::from(hint >> 1);
        let p0 = if (hint & 1) == 0 {
            Point {
                x: a * Fp2::from_i32(n),
                z: Fp2::ONE,
            }
        } else {
            Point {
                x: -a,
                z: Fp2 {
                    re: Fp::ONE,
                    im: Fp::from_i32(n),
                },
            }
        };
        let q0 = Point {
            x: -(p0.x + a * p0.z),
            z: p0.z,
        };
        (
            ec_add(ec_double(p0, a24_val), p0, p0),
            ec_add(ec_double(q0, a24_val), q0, q0),
        )
    };

    p = ec_double_n(p, a24_val, 324 - bits);
    q = ec_double_n(q, a24_val, 324 - bits);

    let xx = p.x * q.x;
    let zz = p.z * q.z;
    let xz = p.x * q.z;
    let zx = p.z * q.x;
    let denom = (xz - zx).square();
    let scale = denom.conjugate();
    let bxx = (xx - zz).square() * scale;
    let bxz = ((xx + zz) * (xz + zx) + Fp2::two() * a * xz * zx) * scale;
    let bzz = denom * scale;
    if bzz.is_zero() {
        return None;
    }
    let root = (bxz.square() - bxx * bzz).try_sqrt()?;
    let difference = Point {
        x: bxz - root,
        z: bzz,
    };
    Some(if a.is_zero() {
        Basis {
            p,
            q,
            pmq: difference,
        }
    } else {
        Basis {
            p,
            q: difference,
            pmq: q,
        }
    })
}

fn ladder(b: Basis, mut k: u128, a24_val: Fp2) -> Point {
    let (mut p, mut q, mut d) = (b.p, b.q, b.pmq);
    while k > 0 {
        if (k & 1) == 0 {
            d = ec_add(q, d, p);
        } else {
            p = ec_add(q, p, d);
        }
        q = ec_double(q, a24_val);
        k >>= 1;
    }
    p
}

fn try_montgomery(theta: Point) -> Option<Fp2> {
    #[inline]
    fn coeff(x: Fp2, z: Fp2) -> Point {
        let u = x.square().square();
        let v = z.square().square();
        Point {
            x: Fp2::two() * (u + v),
            z: u - v,
        }
    }

    #[inline]
    fn max_fp2(x: Fp2, y: Fp2) -> Fp2 {
        match x.im.cmp_value(y.im) {
            Ordering::Greater => x,
            Ordering::Equal if x.re.cmp_value(y.re) == Ordering::Greater => x,
            _ => y,
        }
    }

    let (x, z) = (theta.x, theta.z);
    let p = coeff(x, z);
    let q = coeff(x + z, x - z);
    let r = coeff(Fp2::I * x + z, x + Fp2::I * z);
    let denom = p.z * q.z * r.z;
    if denom.is_zero() {
        return None;
    }
    let inv = denom.inverse();
    let u = p.x * q.z * r.z * inv;
    let v = q.x * p.z * r.z * inv;
    let w = r.x * p.z * q.z * inv;
    Some(max_fp2(
        max_fp2(u, -u),
        max_fp2(max_fp2(v, -v), max_fp2(w, -w)),
    ))
}

fn try_challenge_curve(kernel: Point, a: Fp2) -> Option<Fp2> {
    const LENGTH: usize = CHALLENGE_ORDER_BITS / 2;
    let mut pending = [Point::default(); 8];
    let mut remaining = [0usize; 8];
    pending[0] = kernel;
    remaining[0] = LENGTH;
    let mut top = 0usize;
    let mut curve = Point {
        x: a24(a),
        z: Fp2::ONE,
    };

    for step in 0..(LENGTH - 1) {
        while remaining[top] > 1 {
            let mut t = pending[top];
            let split = remaining[top] / 2;
            for _ in 0..(split * 2) {
                let plus = (t.x + t.z).square();
                let minus = (t.x - t.z).square();
                let d = plus - minus;
                let minus_z = minus * curve.z;
                t = Point {
                    x: plus * minus_z,
                    z: (minus_z + d * curve.x) * d,
                };
            }
            remaining[top + 1] = remaining[top] - split;
            top += 1;
            pending[top] = t;
        }

        let k = pending[top];
        if step == 0 {
            let twice = ec_double(k, curve.x);
            if twice.x.is_zero() || !is_two_torsion(twice, a) {
                return None;
            }
        }

        let z2 = k.z.square();
        let z4 = z2.square();
        curve = Point {
            x: z4 - k.x.square().square(),
            z: z4,
        };
        let u = k.x - k.z;
        let v = k.x + k.z;
        let twice_z = z2 + z2;
        let w = twice_z + twice_z;
        for i in 0..top {
            let x = pending[i].x + pending[i].z;
            let z = pending[i].x - pending[i].z;
            let d = x * z * w;
            let xu = x * u;
            let zv = z * v;
            let sum = (xu + zv).square();
            let diff = (xu - zv).square();
            pending[i] = Point {
                x: (d + sum) * sum,
                z: diff * (d - diff),
            };
            remaining[i] -= 1;
        }
        top = top.saturating_sub(1);
    }

    try_montgomery(pending[0])
}

fn try_linear_combination(b: Basis, mut m: Scalar, mut n: Scalar, a24_val: Fp2) -> Option<Point> {
    #[inline]
    fn invalid(p: Point) -> bool {
        p.x.is_zero() || p.z.is_zero()
    }

    let (mut p, mut q, mut d) = (b.p, b.q, b.pmq);
    if invalid(p) || invalid(q) || invalid(d) || (m.is_zero() && n.is_zero()) {
        return None;
    }

    while !m.is_zero() {
        if n < m {
            core::mem::swap(&mut m, &mut n);
            core::mem::swap(&mut p, &mut q);
        }
        if n < m.shl2() {
            n = n.sub_unchecked(m);
            let old_p = p;
            p = ec_add(q, p, d);
            d = old_p;
        } else if n.is_even() == m.is_even() {
            n = n.sub_unchecked(m).shr1();
            p = ec_add(q, p, d);
            q = ec_double(q, a24_val);
        } else if n.is_even() {
            n = n.shr1();
            d = ec_add(q, d, p);
            q = ec_double(q, a24_val);
        } else {
            m = m.shr1();
            d = ec_add(p, d, q);
            p = ec_double(p, a24_val);
        }
        if invalid(p) || invalid(q) || invalid(d) {
            return None;
        }
    }

    while n.is_even() {
        n = n.shr1();
        q = ec_double(q, a24_val);
    }
    if !n.is_one() {
        let mut next = ec_double(q, a24_val);
        let diff = q;
        let bits = n.bit_len();
        for bit in (0..bits - 1).rev() {
            let sum = ec_add(q, next, diff);
            if !n.bit(bit) {
                q = ec_double(q, a24_val);
                next = sum;
            } else {
                q = sum;
                next = ec_double(next, a24_val);
            }
        }
    }

    if invalid(q) { None } else { Some(q) }
}

#[allow(clippy::too_many_arguments)]
fn try_compute_bases(
    public_a: Fp2,
    public_hint: u8,
    aux_a: Fp2,
    aux_hint: u8,
    challenge_hint: u8,
    challenge: u128,
    m00: Scalar,
    m01: Scalar,
    m10: Scalar,
    m11: Scalar,
) -> Option<(Fp2, Basis, Basis)> {
    let two = Fp2::two();
    let neg_two = -two;
    if public_a.is_zero()
        || public_a == two
        || public_a == neg_two
        || aux_a == two
        || aux_a == neg_two
        || public_a.is_square() != ((public_hint & 1) != 0)
    {
        return None;
    }

    let pub_a24 = a24(public_a);
    let basis = try_basis(public_a, public_hint, CHALLENGE_ORDER_BITS)?;
    if !has_challenge_order(basis.p, pub_a24)
        || !has_challenge_order(basis.q, pub_a24)
        || !has_challenge_order(basis.pmq, pub_a24)
        || basis.pmq.x.is_zero()
    {
        return None;
    }

    let kernel = ladder(basis, challenge, pub_a24);
    let challenge_a = try_challenge_curve(kernel, public_a)?;
    let canonical = try_basis(challenge_a, challenge_hint, BASIS_ORDER_BITS)?;
    let aux_basis = try_basis(aux_a, aux_hint, BASIS_ORDER_BITS)?;

    let chal_a24 = a24(challenge_a);
    let p = try_linear_combination(canonical, m00, m10, chal_a24)?;
    let q = try_linear_combination(canonical, m01, m11, chal_a24)?;
    let challenge_basis = Basis {
        p,
        q,
        pmq: canonical.pmq,
    };
    Some((challenge_a, challenge_basis, aux_basis))
}

// ---------------------------------------------------------------------------
// Gluing & 2-dimensional Theta isogeny chain
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Theta {
    x: Fp2,
    y: Fp2,
    z: Fp2,
    t: Fp2,
}

impl Theta {
    #[inline]
    fn hadamard(self) -> Self {
        let a = self.x + self.y;
        let b = self.x - self.y;
        let c = self.z + self.t;
        let d = self.z - self.t;
        Self {
            x: a + c,
            y: b + d,
            z: a - c,
            t: b - d,
        }
    }

    #[inline]
    fn square(self) -> Self {
        Self {
            x: self.x.square(),
            y: self.y.square(),
            z: self.z.square(),
            t: self.t.square(),
        }
    }

    #[inline]
    fn multiply(self, other: Self) -> Self {
        Self {
            x: self.x * other.x,
            y: self.y * other.y,
            z: self.z * other.z,
            t: self.t * other.t,
        }
    }

    #[inline]
    fn reciprocal(self) -> Self {
        let xy = self.x * self.y;
        let zt = self.z * self.t;
        Self {
            x: self.y * zt,
            y: self.x * zt,
            z: self.t * xy,
            t: self.z * xy,
        }
    }

    #[inline]
    fn transform(self, dual: bool) -> Self {
        let v = if dual { self.hadamard() } else { self };
        v.square().hadamard()
    }

    #[inline]
    fn double(self, inv_square: Self, inv_dual: Self) -> Self {
        self.square()
            .hadamard()
            .square()
            .multiply(inv_square)
            .hadamard()
            .multiply(inv_dual)
    }
}

#[derive(Clone, Copy, Default)]
struct ThetaPair {
    p: Theta,
    q: Theta,
}

#[derive(Clone, Copy, Default)]
struct Couple {
    c: Point,
    a: Point,
}

impl Couple {
    #[inline]
    fn twice(self, c24: Fp2, a24_val: Fp2) -> Self {
        Self {
            c: ec_double(self.c, c24),
            a: ec_double(self.a, a24_val),
        }
    }

    #[inline]
    fn sum(self, other: Self, diff: Self) -> Self {
        Self {
            c: ec_add(self.c, other.c, diff.c),
            a: ec_add(self.a, other.a, diff.a),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Lift {
    even: Couple,
    odd: Couple,
}

impl Lift {
    fn advance(self, seed: Couple, c24: Fp2, a24_val: Fp2, count: usize) -> Self {
        let mut even = self.even;
        let mut odd = self.odd;
        for _ in 0..count {
            odd = even.sum(odd, seed);
            even = even.twice(c24, a24_val);
        }
        Self { even, odd }
    }
}

#[derive(Clone, Copy)]
struct Translation {
    a: Fp2,
    b: Fp2,
    c: Fp2,
}

impl Translation {
    #[inline]
    fn tensor_row(self, other: Self) -> Theta {
        Theta {
            x: self.a * other.a,
            y: self.a * other.b,
            z: self.b * other.a,
            t: self.b * other.b,
        }
    }

    #[inline]
    fn on_first(self, row: Theta) -> Theta {
        Theta {
            x: self.a * row.x + self.c * row.z,
            y: self.a * row.y + self.c * row.t,
            z: self.b * row.x - self.a * row.z,
            t: self.b * row.y - self.a * row.t,
        }
    }

    #[inline]
    fn on_second(self, row: Theta) -> Theta {
        Theta {
            x: self.a * row.x + self.c * row.y,
            y: self.b * row.x - self.a * row.y,
            z: self.a * row.z + self.c * row.t,
            t: self.b * row.z - self.a * row.t,
        }
    }
}

struct Translations {
    delta: Fp2,
    p: Translation,
    q: Translation,
    sum: Translation,
}

fn try_translations(p: Point, q: Point, a: Fp2, a24_val: Fp2) -> Option<Translations> {
    let p2 = ec_double(p, a24_val);
    let q2 = ec_double(q, a24_val);
    if !is_two_torsion(p2, a) || !is_two_torsion(q2, a) || p2.x * q2.z == p2.z * q2.x {
        return None;
    }

    let plus = Fp2::I * (p.x + p.z) * (q.x - q.z);
    let minus = (p.x - p.z) * (q.x + q.z);
    let position = if p.x == p.z {
        0
    } else if p.x == -p.z {
        1
    } else if q.x == q.z {
        2
    } else if q.x == -q.z {
        3
    } else if plus == -minus {
        4
    } else if plus == minus {
        5
    } else {
        return None;
    };

    let other = if position < 2 { q } else { p };
    let xx = other.x.square();
    let zz = other.z.square();
    let delta = xx - zz;
    let sum = xx + zz;
    let cross = Fp2::two() * other.x * other.z;
    let d = if (position & 1) == 0 { -delta } else { delta };
    let i = if matches!(position, 0 | 3 | 4) {
        Fp2::I
    } else {
        -Fp2::I
    };
    let mut g1 = Translation {
        a: -sum,
        b: cross,
        c: -cross,
    };
    let mut g2 = Translation {
        a: Fp2::ZERO,
        b: d,
        c: d,
    };
    let mut g3 = Translation {
        a: i * cross,
        b: -(i * sum),
        c: i * sum,
    };
    if position < 2 {
        core::mem::swap(&mut g1, &mut g2);
    }
    if position >= 4 {
        core::mem::swap(&mut g2, &mut g3);
    }
    Some(Translations {
        delta,
        p: g1,
        q: g2,
        sum: g3,
    })
}

struct GluingMatrix {
    r0: Theta,
    r1: Theta,
    r2: Theta,
    r3: Theta,
}

impl GluingMatrix {
    fn create(c: &Translations, a: &Translations) -> Self {
        let delta = c.delta * a.delta;
        let u = c.p.tensor_row(a.p);
        let v = c.q.tensor_row(a.q);
        let w = c.sum.tensor_row(a.sum);
        let first = Theta {
            x: delta + u.x + v.x - w.x,
            y: u.y + v.y - w.y,
            z: u.z + v.z - w.z,
            t: u.t + v.t - w.t,
        };
        let second = a.q.on_second(first);
        Self {
            r0: Self::scale(first, delta),
            r1: Self::scale(second, c.delta),
            r2: Self::scale(c.p.on_first(first), a.delta),
            r3: c.p.on_first(second),
        }
    }

    #[inline]
    fn scale(p: Theta, k: Fp2) -> Theta {
        Theta {
            x: k * p.x,
            y: k * p.y,
            z: k * p.z,
            t: k * p.t,
        }
    }

    #[inline]
    fn dot(r: Theta, p: Theta) -> Fp2 {
        r.x * p.x + r.y * p.y + r.z * p.z + r.t * p.t
    }

    #[inline]
    fn apply(&self, p: Couple) -> Theta {
        let t = Theta {
            x: p.c.x * p.a.x,
            y: p.c.x * p.a.z,
            z: p.c.z * p.a.x,
            t: p.c.z * p.a.z,
        };
        Theta {
            x: Self::dot(self.r0, t),
            y: Self::dot(self.r1, t),
            z: Self::dot(self.r2, t),
            t: Self::dot(self.r3, t),
        }
    }

    #[inline]
    fn image(&self, lift: Lift, seed: Couple, inverse: Theta) -> Theta {
        let sum = lift.even.sum(seed, lift.odd);
        self.apply(sum)
            .multiply(self.apply(lift.odd))
            .hadamard()
            .multiply(inverse)
    }
}

// Capacity = floor(log2(RESPONSE_BITS - 1)) + 2 = 7 + 2 = 9.
const THETA_CAPACITY: usize = 9;

fn try_glue(
    challenge_a: Fp2,
    challenge: Basis,
    aux_a: Fp2,
    aux: Basis,
    kernel: &mut [ThetaPair; THETA_CAPACITY],
    remaining: &mut [usize; THETA_CAPACITY],
) -> Option<(usize, Theta)> {
    if challenge.p.z.is_zero() || challenge.q.z.is_zero() || aux.p.z.is_zero() || aux.q.z.is_zero()
    {
        return None;
    }

    let c24 = a24(challenge_a);
    let a24_val = a24(aux_a);
    let p = Couple {
        c: challenge.p,
        a: aux.p,
    };
    let q = Couple {
        c: challenge.q,
        a: aux.q,
    };
    let zero = Couple {
        c: Point {
            x: Fp2::ONE,
            z: Fp2::ZERO,
        },
        a: Point {
            x: Fp2::ONE,
            z: Fp2::ZERO,
        },
    };
    let mut lifts = [(Lift::default(), Lift::default()); THETA_CAPACITY];
    lifts[0] = (Lift { even: p, odd: zero }, Lift { even: q, odd: zero });
    remaining[0] = RESPONSE_BITS;
    let mut top = 0usize;

    while remaining[top] > 1 {
        let count = if remaining[top] >= 16 {
            remaining[top] / 2
        } else {
            remaining[top] - 1
        };
        lifts[top + 1] = (
            lifts[top].0.advance(p, c24, a24_val, count),
            lifts[top].1.advance(q, c24, a24_val, count),
        );
        remaining[top + 1] = remaining[top] - count;
        top += 1;
    }

    let p8 = lifts[top].0.even;
    let q8 = lifts[top].1.even;
    let p4 = p8.twice(c24, a24_val);
    let q4 = q8.twice(c24, a24_val);
    let c_tr = try_translations(p4.c, q4.c, challenge_a, c24)?;
    let a_tr = try_translations(p4.a, q4.a, aux_a, a24_val)?;

    let matrix = GluingMatrix::create(&c_tr, &a_tr);
    let u = matrix.apply(p8).square().hadamard();
    let v = matrix.apply(q8).square().hadamard();
    if !u.t.is_zero()
        || !v.t.is_zero()
        || u.x.is_zero()
        || u.y.is_zero()
        || u.z.is_zero()
        || v.x.is_zero()
        || v.z.is_zero()
    {
        return None;
    }

    let x = u.x * v.x;
    let y = u.y * v.x;
    let z = u.x * v.z;
    let yz = u.y * v.z;
    let origin = Theta {
        x,
        y,
        z,
        t: Fp2::ZERO,
    }
    .hadamard();
    let p1 = u.z * y;
    let p2 = u.x * yz;
    let q1 = v.y * z;
    let q2 = v.x * yz;
    let image_p = matrix.image(
        lifts[top].0,
        p,
        Theta {
            x: p1,
            y: p1,
            z: p2,
            t: p2,
        },
    );
    let image_q = matrix.image(
        lifts[top].1,
        q,
        Theta {
            x: q1,
            y: q2,
            z: q1,
            t: q2,
        },
    );
    kernel[0] = ThetaPair {
        p: image_p.hadamard(),
        q: image_q.hadamard(),
    };
    remaining[0] -= 1;
    let inverse_p = image_p.reciprocal();
    let inverse_q = image_q.reciprocal();
    for i in 1..top {
        kernel[i] = ThetaPair {
            p: matrix.image(lifts[i].0, p, inverse_p).hadamard(),
            q: matrix.image(lifts[i].1, q, inverse_q).hadamard(),
        };
        remaining[i] -= 1;
    }
    Some((top - 1, origin))
}

fn try_commitment(
    challenge_a: Fp2,
    challenge_basis: Basis,
    aux_a: Fp2,
    aux_basis: Basis,
) -> Option<Fp2> {
    let mut remaining = [0usize; THETA_CAPACITY];
    let mut kernel = [ThetaPair::default(); THETA_CAPACITY];
    let (mut top, mut origin) = try_glue(
        challenge_a,
        challenge_basis,
        aux_a,
        aux_basis,
        &mut kernel,
        &mut remaining,
    )?;

    let mut inverse_dual = origin.reciprocal();
    for step in 1..RESPONSE_BITS {
        if remaining[top] > 1 {
            let inverse_square = origin.square().hadamard().reciprocal();
            while remaining[top] > 1 {
                let count = remaining[top] / 2;
                let mut p = kernel[top].p;
                let mut q = kernel[top].q;
                for _ in 0..count {
                    p = p.double(inverse_square, inverse_dual);
                    q = q.double(inverse_square, inverse_dual);
                }
                kernel[top + 1] = ThetaPair { p, q };
                remaining[top + 1] = remaining[top] - count;
                top += 1;
            }
        }

        let dual = step != 1;
        let u = kernel[top].p.transform(dual);
        let v = kernel[top].q.transform(dual);
        let left = u.y * v.t;
        let right = u.x * v.z;
        inverse_dual = Theta {
            x: left * v.z,
            y: right * v.t,
            z: left * v.x,
            t: right * v.y,
        };

        if step != RESPONSE_BITS - 1
            && (u.x.is_zero()
                || u.y.is_zero()
                || v.x.is_zero()
                || v.y.is_zero()
                || v.z.is_zero()
                || v.t.is_zero()
                || u.z * inverse_dual.z != u.t * inverse_dual.t)
        {
            return None;
        }

        let factor = v.x * v.y;
        origin = Theta {
            x: factor * u.x,
            y: factor * u.y,
            z: inverse_dual.t,
            t: inverse_dual.z,
        };
        for j in 0..top {
            let p = kernel[j].p.transform(dual).multiply(inverse_dual);
            let q = kernel[j].q.transform(dual).multiply(inverse_dual);
            kernel[j] = ThetaPair { p, q };
            remaining[j] -= 1;
        }
        top = top.saturating_sub(1);
    }

    let x = origin.x + origin.z;
    let y = origin.y + origin.t;
    let z = origin.y - origin.t;
    let t = origin.x - origin.z;
    if x.is_zero()
        || y.is_zero()
        || z.is_zero()
        || t.is_zero()
        || x * t != y * z
        || x.square().square() == y.square().square()
    {
        return None;
    }
    try_montgomery(Point { x, z })
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

fn try_read_curve(input: &[u8]) -> Option<Fp2> {
    let re = Fp::from_le_bytes_canonical(&input[..FIELD_BYTES])?;
    let im = Fp::from_le_bytes_canonical(&input[FIELD_BYTES..CURVE_BYTES])?;
    Some(Fp2 { re, im })
}

fn read_scalars_normalized(matrix: &[u8]) -> Option<[Scalar; 4]> {
    let mut scalars = [Scalar::default(); 4];
    let mut normalized = false;
    for (i, slot) in scalars.iter_mut().enumerate() {
        let s = Scalar::from_25_le_bytes(&matrix[i * SCALAR_BYTES..(i + 1) * SCALAR_BYTES]);
        if s >= Scalar::BOUND || (!normalized && s > Scalar::MID) {
            return None;
        }
        normalized |= !s.is_zero() && s < Scalar::MID;
        *slot = s;
    }
    if normalized { Some(scalars) } else { None }
}

/// Verifies a detached 200-byte SQIsign-I (`p324_3`) signature over `message`.
#[must_use]
pub fn verify_sqisign_i(message: &[u8], pubkey: &[u8], signature: &[u8]) -> bool {
    if pubkey.len() != SQISIGN_I_PUBLIC_KEY_LEN || signature.len() != SQISIGN_I_SIGNATURE_LEN {
        return false;
    }

    // Direct basis hints consensus rule: hints 0 and 1 are rejected before arithmetic.
    let pub_hint = pubkey[CURVE_BYTES];
    let aux_hint = signature[SQISIGN_I_SIGNATURE_LEN - 2];
    let chal_hint = signature[SQISIGN_I_SIGNATURE_LEN - 1];
    if pub_hint < 2 || aux_hint < 2 || chal_hint < 2 {
        return false;
    }

    let Some(public_a) = try_read_curve(pubkey) else {
        return false;
    };
    let Some(aux_a) = try_read_curve(signature) else {
        return false;
    };

    let matrix = &signature[CURVE_BYTES..CURVE_BYTES + 4 * SCALAR_BYTES];
    let challenge_bytes = &signature
        [CURVE_BYTES + 4 * SCALAR_BYTES..CURVE_BYTES + 4 * SCALAR_BYTES + CHALLENGE_BYTES];
    let Some([m00, m01, m10, m11]) = read_scalars_normalized(matrix) else {
        return false;
    };

    let mut chal_arr = [0u8; 16];
    chal_arr.copy_from_slice(challenge_bytes);
    let challenge = u128::from_le_bytes(chal_arr);

    let Some((challenge_a, challenge_basis, aux_basis)) = try_compute_bases(
        public_a, pub_hint, aux_a, aux_hint, chal_hint, challenge, m00, m01, m10, m11,
    ) else {
        return false;
    };

    let Some(commitment_a) = try_commitment(challenge_a, challenge_basis, aux_a, aux_basis) else {
        return false;
    };

    let mut encoded = [0u8; CURVE_BYTES];
    encoded[..FIELD_BYTES].copy_from_slice(&commitment_a.re.to_le_bytes());
    encoded[FIELD_BYTES..].copy_from_slice(&commitment_a.im.to_le_bytes());

    let mut expected = [0u8; CHALLENGE_BYTES];
    let mut hasher = Shake256::default();
    hasher.update(b"SQI");
    hasher.update(pubkey);
    hasher.update(&encoded);
    hasher.update(message);
    hasher.finalize_xof().read(&mut expected);

    bool::from(challenge_bytes.ct_eq(&expected))
}
