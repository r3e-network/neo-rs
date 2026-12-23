//! Pure-Rust compressed UOV-Is-pkc (`OV(16, 160, 64)`) signature verification
//! matching Neo `v3.11.6` (`Neo.Cryptography.PostQuantum.UovIsPkc`).

use aes::Aes128;
use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use sha3::Shake256;
use sha3::digest::{ExtendableOutput, Update, XofReader};
use subtle::ConstantTimeEq;

const VINEGAR: usize = 96;
const OIL: usize = 64;
const VARIABLES: usize = VINEGAR + OIL;
const VECTOR_BYTES: usize = OIL / 2;
const SEED_BYTES: usize = 16;
const SALT_BYTES: usize = 16;
const GENERATED_TERMS: usize = VINEGAR * (VINEGAR + 1) / 2 + VINEGAR * OIL;
const STORED_TERMS: usize = OIL * (OIL + 1) / 2;

/// Length of a compressed UOV-Is-pkc public key (`16 + 2080 * 32 = 66,576` bytes).
pub const UOV_IS_PKC_PUBLIC_KEY_LEN: usize = SEED_BYTES + STORED_TERMS * VECTOR_BYTES;
/// Length of a UOV-Is-pkc signature (`160 / 2 + 16 = 96` bytes).
pub const UOV_IS_PKC_SIGNATURE_LEN: usize = VARIABLES / 2 + SALT_BYTES;

/// Multiplication table for both `GF(16)` nibbles of one byte, modulo `x^4 + x + 1`.
const fn create_products() -> [u8; 16 * 256] {
    let mut table = [0u8; 16 * 256];
    let mut factor = 0usize;
    while factor < 16 {
        let mut value = 0usize;
        while value < 256 {
            let mut product = 0usize;
            let mut x = value;
            let mut b = factor;
            while b != 0 {
                if (b & 1) != 0 {
                    product ^= x;
                }
                x = ((x & 0x77) << 1) ^ (((x & 0x88) >> 3) * 3);
                b >>= 1;
            }
            table[(factor << 8) | value] = product as u8;
            value += 1;
        }
        factor += 1;
    }
    table
}

const GF16_PRODUCTS: [u8; 16 * 256] = create_products();

fn compute_monomials(sig_vec: &[u8], terms: &mut [u8; GENERATED_TERMS + STORED_TERMS]) {
    let mut x = [0u8; VARIABLES];
    for (i, &b) in sig_vec.iter().enumerate() {
        x[2 * i] = b & 0x0F;
        x[2 * i + 1] = b >> 4;
    }

    let mut offset = 0usize;
    // P1 upper triangle including diagonal
    for i in 0..VINEGAR {
        let row = &GF16_PRODUCTS[(usize::from(x[i]) << 8)..((usize::from(x[i]) + 1) << 8)];
        for &xj in &x[i..VINEGAR] {
            terms[offset] = row[usize::from(xj)];
            offset += 1;
        }
    }
    // P2 rectangle (vinegar x oil)
    for &xi in &x[..VINEGAR] {
        let row = &GF16_PRODUCTS[(usize::from(xi) << 8)..((usize::from(xi) + 1) << 8)];
        for &xj in &x[VINEGAR..VARIABLES] {
            terms[offset] = row[usize::from(xj)];
            offset += 1;
        }
    }
    // P3 upper triangle including diagonal
    for i in VINEGAR..VARIABLES {
        let row = &GF16_PRODUCTS[(usize::from(x[i]) << 8)..((usize::from(x[i]) + 1) << 8)];
        for &xj in &x[i..VARIABLES] {
            terms[offset] = row[usize::from(xj)];
            offset += 1;
        }
    }
    debug_assert_eq!(offset, GENERATED_TERMS + STORED_TERMS);
}

#[inline]
fn xor_32(dst: &mut [u8; VECTOR_BYTES], src: &[u8]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= s;
    }
}

fn evaluate_map(
    seed: &[u8],
    p3: &[u8],
    terms: &[u8; GENERATED_TERMS + STORED_TERMS],
) -> [u8; VECTOR_BYTES] {
    let cipher = Aes128::new(GenericArray::from_slice(seed));
    let mut sums = [[0u8; VECTOR_BYTES]; 16];

    // Batch 4 non-zero terms (8 AES blocks) at a time so hardware AES-NI/NEON
    // pipelines across 8 blocks inside the safe `aes` crate.
    let mut blocks = [GenericArray::from([0u8; 16]); 8];
    let mut weights = [0u8; 4];
    let mut queued = 0usize;

    for (i, &w) in terms[..GENERATED_TERMS].iter().enumerate() {
        if w == 0 {
            continue;
        }
        let c0 = (2 * i) as u32;
        let c1 = c0 + 1;
        let b0 = &mut blocks[2 * queued];
        b0[..12].fill(0);
        b0[12..16].copy_from_slice(&c0.to_be_bytes());
        let b1 = &mut blocks[2 * queued + 1];
        b1[..12].fill(0);
        b1[12..16].copy_from_slice(&c1.to_be_bytes());
        weights[queued] = w;
        queued += 1;

        if queued == 4 {
            cipher.encrypt_blocks(&mut blocks);
            for q in 0..4 {
                let dst = &mut sums[usize::from(weights[q])];
                for j in 0..16 {
                    dst[j] ^= blocks[2 * q][j];
                    dst[16 + j] ^= blocks[2 * q + 1][j];
                }
            }
            queued = 0;
        }
    }

    if queued > 0 {
        cipher.encrypt_blocks(&mut blocks[..2 * queued]);
        for q in 0..queued {
            let dst = &mut sums[usize::from(weights[q])];
            for j in 0..16 {
                dst[j] ^= blocks[2 * q][j];
                dst[16 + j] ^= blocks[2 * q + 1][j];
            }
        }
    }

    // Accumulate stored P3 coefficients by weight.
    for i in 0..STORED_TERMS {
        let w = terms[GENERATED_TERMS + i];
        if w != 0 {
            xor_32(
                &mut sums[usize::from(w)],
                &p3[i * VECTOR_BYTES..(i + 1) * VECTOR_BYTES],
            );
        }
    }

    // GF(16) multiplication distributes over XOR: scale each nonzero weight once.
    let mut result = [0u8; VECTOR_BYTES];
    for (factor, sum) in sums.iter().enumerate().skip(1) {
        let row = &GF16_PRODUCTS[(factor << 8)..((factor + 1) << 8)];
        for j in 0..VECTOR_BYTES {
            result[j] ^= row[usize::from(sum[j])];
        }
    }
    result
}

/// Verifies a detached 96-byte UOV-Is-pkc signature over `message` against a
/// 66,576-byte compressed public key.
#[must_use]
pub fn verify_uov_is_pkc(message: &[u8], pubkey: &[u8], signature: &[u8]) -> bool {
    if pubkey.len() != UOV_IS_PKC_PUBLIC_KEY_LEN || signature.len() != UOV_IS_PKC_SIGNATURE_LEN {
        return false;
    }

    let mut terms = [0u8; GENERATED_TERMS + STORED_TERMS];
    compute_monomials(&signature[..(VARIABLES / 2)], &mut terms);
    let actual = evaluate_map(&pubkey[..SEED_BYTES], &pubkey[SEED_BYTES..], &terms);

    let mut expected = [0u8; VECTOR_BYTES];
    let mut hasher = Shake256::default();
    hasher.update(message);
    hasher.update(&signature[signature.len() - SALT_BYTES..]);
    hasher.finalize_xof().read(&mut expected);

    bool::from(actual.ct_eq(&expected))
}
