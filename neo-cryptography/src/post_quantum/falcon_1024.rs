//! Pure-Rust Falcon-padded-1024 signature verification matching Neo `v3.11.6`
//! (`LatticeSignatures.VerifyFalconPadded1024` + BouncyCastle `FalconSigner`).

use sha3::Shake256;
use sha3::digest::{ExtendableOutput, Update, XofReader};

/// Length of a Falcon-1024 encoded public key (`0x0a || 1,792 B`).
pub const FALCON_1024_PUBLIC_KEY_LEN: usize = 1793;
/// Length of a Falcon-padded-1024 signature (`0x3a || 40 B nonce || 1,239 B padded s2`).
pub const FALCON_1024_SIGNATURE_LEN: usize = 1280;

const N: usize = 1024;
const Q: u32 = 12289;
const Q_HALF: u32 = 6144;
/// Falcon-1024 squared Euclidean norm bound (`l2bound[10] = floor(1.1 * sigma * sqrt(2*n))^2`).
const L2_BOUND: u64 = 70_265_242;
const NONCE_LEN: usize = 40;
/// Minimum compressed signature length: 1-byte header + 40-byte nonce + 1024 * 9 / 8 bytes.
const MIN_COMPRESSED_LEN: usize = 1 + NONCE_LEN + N * 9 / 8;
/// Primitive 2048-th root of unity modulo `Q = 12289` (`11^6 mod 12289 = 1945`).
const PSI: u32 = 1945;
/// `N^-1 mod Q` (`1024 * 12277 = 12571648 = 1023 * 12289 + 1`).
const INV_N: u32 = 12277;

const fn mod_pow(mut base: u32, mut exp: u32) -> u32 {
    let mut acc = 1u32;
    while exp > 0 {
        if (exp & 1) != 0 {
            acc = (acc * base) % Q;
        }
        base = (base * base) % Q;
        exp >>= 1;
    }
    acc
}

const fn bit_rev_10(mut x: usize) -> usize {
    let mut r = 0usize;
    let mut i = 0;
    while i < 10 {
        r = (r << 1) | (x & 1);
        x >>= 1;
        i += 1;
    }
    r
}

const fn build_ntt_tables() -> ([u16; N], [u16; N]) {
    let mut fwd = [0u16; N];
    let mut inv = [0u16; N];
    let psi_inv = mod_pow(PSI, Q - 2);
    let mut p_fwd = 1u32;
    let mut p_inv = 1u32;
    let mut i = 0usize;
    while i < N {
        let br = bit_rev_10(i);
        fwd[br] = p_fwd as u16;
        inv[br] = p_inv as u16;
        p_fwd = (p_fwd * PSI) % Q;
        p_inv = (p_inv * psi_inv) % Q;
        i += 1;
    }
    (fwd, inv)
}

const NTT_TABLES: ([u16; N], [u16; N]) = build_ntt_tables();
const GM_FWD: [u16; N] = NTT_TABLES.0;
const GM_INV: [u16; N] = NTT_TABLES.1;

/// Forward negacyclic NTT modulo `X^1024 + 1` and `Q = 12289` (Cooley-Tukey).
fn ntt_forward(a: &mut [u16; N]) {
    let mut t = N;
    let mut m = 1usize;
    while m < N {
        t >>= 1;
        let mut i = 0usize;
        while i < m {
            let j1 = 2 * i * t;
            let j2 = j1 + t;
            let s = u32::from(GM_FWD[m + i]);
            let mut j = j1;
            while j < j2 {
                let u = u32::from(a[j]);
                let v = (u32::from(a[j + t]) * s) % Q;
                let sum = u + v;
                a[j] = if sum >= Q { sum - Q } else { sum } as u16;
                let diff = if u >= v { u - v } else { u + Q - v };
                a[j + t] = diff as u16;
                j += 1;
            }
            i += 1;
        }
        m <<= 1;
    }
}

/// Inverse negacyclic NTT modulo `X^1024 + 1` and `Q = 12289` (Gentleman-Sande).
fn ntt_inverse(a: &mut [u16; N]) {
    let mut t = 1usize;
    let mut m = N;
    while m > 1 {
        let hm = m >> 1;
        let dt = t << 1;
        let mut i = 0usize;
        let mut j1 = 0usize;
        while i < hm {
            let j2 = j1 + t;
            let s = u32::from(GM_INV[hm + i]);
            let mut j = j1;
            while j < j2 {
                let u = u32::from(a[j]);
                let v = u32::from(a[j + t]);
                let sum = u + v;
                a[j] = if sum >= Q { sum - Q } else { sum } as u16;
                let diff = if u >= v { u - v } else { u + Q - v };
                a[j + t] = ((diff * s) % Q) as u16;
                j += 1;
            }
            i += 1;
            j1 += dt;
        }
        t = dt;
        m = hm;
    }
    for coeff in a.iter_mut() {
        *coeff = ((u32::from(*coeff) * INV_N) % Q) as u16;
    }
}

/// Decodes 1,792 bytes of packed 14-bit big-endian coefficients in `[0, Q - 1]`.
fn decode_public_key(bytes: &[u8]) -> Option<[u16; N]> {
    if bytes.len() != N * 14 / 8 {
        return None;
    }
    let mut h = [0u16; N];
    let mut acc = 0u32;
    let mut acc_len = 0u32;
    let mut out_idx = 0usize;
    for &b in bytes {
        acc = (acc << 8) | u32::from(b);
        acc_len += 8;
        if acc_len >= 14 {
            acc_len -= 14;
            let w = (acc >> acc_len) & 0x3FFF;
            if w >= Q {
                return None;
            }
            h[out_idx] = w as u16;
            out_idx += 1;
        }
    }
    if out_idx != N || acc_len != 0 {
        return None;
    }
    Some(h)
}

/// Decodes Golomb-Rice compressed Falcon `s2` coefficients (exact match for
/// reference `comp_decode` / BouncyCastle `FalconCodec.comp_decode`).
fn decode_compressed_s2(enc: &[u8]) -> Option<[i16; N]> {
    let mut s2 = [0i16; N];
    let mut acc = 0u32;
    let mut acc_len = 0u32;
    let mut pos = 0usize;

    for coeff in &mut s2 {
        if pos >= enc.len() {
            return None;
        }
        acc = (acc << 8) | u32::from(enc[pos]);
        pos += 1;
        let b = acc >> acc_len;
        let sign = (b & 0x80) != 0;
        let mut mag = b & 0x7F;

        loop {
            if acc_len == 0 {
                if pos >= enc.len() {
                    return None;
                }
                acc = (acc << 8) | u32::from(enc[pos]);
                pos += 1;
                acc_len = 8;
            }
            acc_len -= 1;
            if ((acc >> acc_len) & 1) != 0 {
                break;
            }
            mag += 128;
            if mag > 2047 {
                return None;
            }
        }

        // Negative zero is non-canonical and rejected.
        if sign && mag == 0 {
            return None;
        }
        *coeff = if sign { -(mag as i16) } else { mag as i16 };
    }

    // Any unused bits in the final byte must be zero.
    if acc_len > 0 && (acc & ((1u32 << acc_len) - 1)) != 0 {
        return None;
    }
    // Since trailing zero bytes were already stripped, every byte must be consumed.
    if pos != enc.len() {
        return None;
    }
    Some(s2)
}

/// Hashes `nonce || message` to a degree-1024 polynomial in `Z_12289` via SHAKE256.
fn hash_to_point(nonce: &[u8], message: &[u8]) -> [u16; N] {
    let mut hasher = Shake256::default();
    hasher.update(nonce);
    hasher.update(message);
    let mut reader = hasher.finalize_xof();

    let mut hm = [0u16; N];
    let mut idx = 0usize;
    let mut buf = [0u8; 2];
    while idx < N {
        reader.read(&mut buf);
        let mut w = u32::from(u16::from_be_bytes(buf));
        if w < 61445 {
            while w >= Q {
                w -= Q;
            }
            hm[idx] = w as u16;
            idx += 1;
        }
    }
    hm
}

/// Verifies a detached Falcon-padded-1024 signature over `message`.
#[must_use]
pub fn verify_falcon_padded_1024(message: &[u8], pubkey: &[u8], signature: &[u8]) -> bool {
    if pubkey.len() != FALCON_1024_PUBLIC_KEY_LEN
        || signature.len() != FALCON_1024_SIGNATURE_LEN
        || pubkey[0] != 0x0a
        || signature[0] != 0x3a
    {
        return false;
    }

    // Strip only whole trailing zero bytes (canonical zero padding).
    let trimmed_len = signature
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |last| last + 1);
    let compressed = &signature[..trimmed_len];
    if compressed.len() < MIN_COMPRESSED_LEN {
        return false;
    }

    let Some(mut h) = decode_public_key(&pubkey[1..]) else {
        return false;
    };
    let Some(s2) = decode_compressed_s2(&compressed[1 + NONCE_LEN..]) else {
        return false;
    };
    let hm = hash_to_point(&compressed[1..1 + NONCE_LEN], message);

    let mut tt = [0u16; N];
    for i in 0..N {
        let v = i32::from(s2[i]);
        tt[i] = if v < 0 {
            (v + Q as i32) as u16
        } else {
            v as u16
        };
    }

    ntt_forward(&mut h);
    ntt_forward(&mut tt);
    for i in 0..N {
        tt[i] = ((u32::from(tt[i]) * u32::from(h[i])) % Q) as u16;
    }
    ntt_inverse(&mut tt);

    let mut norm_sq = 0u64;
    for i in 0..N {
        let hm_i = u32::from(hm[i]);
        let prod_i = u32::from(tt[i]);
        let diff = if hm_i >= prod_i {
            hm_i - prod_i
        } else {
            hm_i + Q - prod_i
        };
        let s1 = if diff > Q_HALF {
            diff as i64 - i64::from(Q)
        } else {
            i64::from(diff)
        };
        let s2_i = i64::from(s2[i]);
        norm_sq += (s1 * s1) as u64 + (s2_i * s2_i) as u64;
    }

    norm_sq <= L2_BOUND
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntt_matches_schoolbook_negacyclic_mul() {
        let mut a = [0u16; N];
        let mut b = [0u16; N];
        let mut seed = 0x1234_5678_9abc_def0u64;
        for i in 0..N {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            a[i] = ((seed >> 32) % u64::from(Q)) as u16;
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            b[i] = ((seed >> 32) % u64::from(Q)) as u16;
        }

        let mut expected = [0u32; N];
        for i in 0..N {
            let ai = u32::from(a[i]);
            for j in 0..N {
                let prod = (ai * u32::from(b[j])) % Q;
                if i + j < N {
                    expected[i + j] = (expected[i + j] + prod) % Q;
                } else {
                    let idx = i + j - N;
                    expected[idx] = (expected[idx] + Q - prod) % Q;
                }
            }
        }

        let mut fa = a;
        let mut fb = b;
        ntt_forward(&mut fa);
        ntt_forward(&mut fb);
        for i in 0..N {
            fa[i] = ((u32::from(fa[i]) * u32::from(fb[i])) % Q) as u16;
        }
        ntt_inverse(&mut fa);

        for i in 0..N {
            assert_eq!(u32::from(fa[i]), expected[i], "mismatch at coeff {i}");
        }
    }
}
