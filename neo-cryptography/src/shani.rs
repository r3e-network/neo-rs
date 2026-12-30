#![allow(unsafe_code)]
//! Runtime-dispatched x86-64 hardware SHA-NI (`sha`, `sse4.1`, `ssse3`)
//! single- and double-SHA-256 (`Crypto::sha256` and `Crypto::hash256`).
//!
//! Eliminates per-call `ring` FFI context setup overhead and fuses double
//! SHA-256 (`SHA256(SHA256(data))`) directly in XMM registers without writing
//! or byte-swapping the intermediate 32-byte digest through memory.

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{
    __m128i, _mm_add_epi32, _mm_alignr_epi8, _mm_loadu_si128, _mm_set_epi32, _mm_set_epi64x,
    _mm_sha256msg1_epu32, _mm_sha256msg2_epu32, _mm_sha256rnds2_epu32, _mm_shuffle_epi8,
    _mm_shuffle_epi32, _mm_storeu_si128, _mm_unpackhi_epi64, _mm_unpacklo_epi64,
};

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn has_shani() -> bool {
    std::arch::is_x86_feature_detected!("sha")
        && std::arch::is_x86_feature_detected!("sse4.1")
        && std::arch::is_x86_feature_detected!("ssse3")
}

/// SHA-256 round constants grouped in 16 vectors of 4 words (little-endian lane order).
#[cfg(target_arch = "x86_64")]
#[repr(align(16))]
struct AlignedK([[u32; 4]; 16]);

#[cfg(target_arch = "x86_64")]
static SHA256_K: AlignedK = AlignedK([
    [0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5],
    [0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5],
    [0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3],
    [0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174],
    [0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc],
    [0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da],
    [0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7],
    [0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967],
    [0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13],
    [0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85],
    [0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3],
    [0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070],
    [0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5],
    [0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3],
    [0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208],
    [0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2],
]);

/// Compresses 4 pre-loaded host-endian message schedule vectors `(msg0..msg3)`
/// into SHA-NI state registers `(state0 = [A,B,E,F], state1 = [C,D,G,H])`.
///
/// # Safety
/// Caller must ensure CPU supports `sha`, `sse4.1`, and `ssse3`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1,ssse3")]
#[inline]
unsafe fn compress_vectors(
    state0: &mut __m128i,
    state1: &mut __m128i,
    mut msg0: __m128i,
    mut msg1: __m128i,
    mut msg2: __m128i,
    mut msg3: __m128i,
) {
    // SAFETY: Caller guarantees `sha`, `sse4.1`, `ssse3` features are available;
    // `SHA256_K.0` is 16-byte aligned and holds 16 valid `[u32; 4]` entries.
    unsafe {
        let abef_save = *state0;
        let cdgh_save = *state1;
        let k_ptr = SHA256_K.0.as_ptr().cast::<__m128i>();

        macro_rules! k {
            ($idx:expr) => {
                _mm_loadu_si128(k_ptr.add($idx))
            };
        }
        macro_rules! rounds4 {
            ($m:expr, $kidx:expr) => {
                let mut wk = _mm_add_epi32($m, k!($kidx));
                *state1 = _mm_sha256rnds2_epu32(*state1, *state0, wk);
                wk = _mm_shuffle_epi32(wk, 0x0E);
                *state0 = _mm_sha256rnds2_epu32(*state0, *state1, wk);
            };
        }

        // Rounds 0..3
        rounds4!(msg0, 0);

        // Rounds 4..7
        rounds4!(msg1, 1);
        msg0 = _mm_sha256msg1_epu32(msg0, msg1);

        // Rounds 8..11
        rounds4!(msg2, 2);
        msg1 = _mm_sha256msg1_epu32(msg1, msg2);

        // Rounds 12..15
        rounds4!(msg3, 3);
        let mut tmp = _mm_alignr_epi8(msg3, msg2, 4);
        msg0 = _mm_add_epi32(msg0, tmp);
        msg0 = _mm_sha256msg2_epu32(msg0, msg3);
        msg2 = _mm_sha256msg1_epu32(msg2, msg3);

        // Rounds 16..19
        rounds4!(msg0, 4);
        tmp = _mm_alignr_epi8(msg0, msg3, 4);
        msg1 = _mm_add_epi32(msg1, tmp);
        msg1 = _mm_sha256msg2_epu32(msg1, msg0);
        msg3 = _mm_sha256msg1_epu32(msg3, msg0);

        // Rounds 20..23
        rounds4!(msg1, 5);
        tmp = _mm_alignr_epi8(msg1, msg0, 4);
        msg2 = _mm_add_epi32(msg2, tmp);
        msg2 = _mm_sha256msg2_epu32(msg2, msg1);
        msg0 = _mm_sha256msg1_epu32(msg0, msg1);

        // Rounds 24..27
        rounds4!(msg2, 6);
        tmp = _mm_alignr_epi8(msg2, msg1, 4);
        msg3 = _mm_add_epi32(msg3, tmp);
        msg3 = _mm_sha256msg2_epu32(msg3, msg2);
        msg1 = _mm_sha256msg1_epu32(msg1, msg2);

        // Rounds 28..31
        rounds4!(msg3, 7);
        tmp = _mm_alignr_epi8(msg3, msg2, 4);
        msg0 = _mm_add_epi32(msg0, tmp);
        msg0 = _mm_sha256msg2_epu32(msg0, msg3);
        msg2 = _mm_sha256msg1_epu32(msg2, msg3);

        // Rounds 32..35
        rounds4!(msg0, 8);
        tmp = _mm_alignr_epi8(msg0, msg3, 4);
        msg1 = _mm_add_epi32(msg1, tmp);
        msg1 = _mm_sha256msg2_epu32(msg1, msg0);
        msg3 = _mm_sha256msg1_epu32(msg3, msg0);

        // Rounds 36..39
        rounds4!(msg1, 9);
        tmp = _mm_alignr_epi8(msg1, msg0, 4);
        msg2 = _mm_add_epi32(msg2, tmp);
        msg2 = _mm_sha256msg2_epu32(msg2, msg1);
        msg0 = _mm_sha256msg1_epu32(msg0, msg1);

        // Rounds 40..43
        rounds4!(msg2, 10);
        tmp = _mm_alignr_epi8(msg2, msg1, 4);
        msg3 = _mm_add_epi32(msg3, tmp);
        msg3 = _mm_sha256msg2_epu32(msg3, msg2);
        msg1 = _mm_sha256msg1_epu32(msg1, msg2);

        // Rounds 44..47
        rounds4!(msg3, 11);
        tmp = _mm_alignr_epi8(msg3, msg2, 4);
        msg0 = _mm_add_epi32(msg0, tmp);
        msg0 = _mm_sha256msg2_epu32(msg0, msg3);
        msg2 = _mm_sha256msg1_epu32(msg2, msg3);

        // Rounds 48..51
        rounds4!(msg0, 12);
        tmp = _mm_alignr_epi8(msg0, msg3, 4);
        msg1 = _mm_add_epi32(msg1, tmp);
        msg1 = _mm_sha256msg2_epu32(msg1, msg0);
        msg3 = _mm_sha256msg1_epu32(msg3, msg0);

        // Rounds 52..55
        rounds4!(msg1, 13);
        tmp = _mm_alignr_epi8(msg1, msg0, 4);
        msg2 = _mm_add_epi32(msg2, tmp);
        msg2 = _mm_sha256msg2_epu32(msg2, msg1);

        // Rounds 56..59
        rounds4!(msg2, 14);
        tmp = _mm_alignr_epi8(msg2, msg1, 4);
        msg3 = _mm_add_epi32(msg3, tmp);
        msg3 = _mm_sha256msg2_epu32(msg3, msg2);

        // Rounds 60..63
        rounds4!(msg3, 15);

        *state0 = _mm_add_epi32(*state0, abef_save);
        *state1 = _mm_add_epi32(*state1, cdgh_save);
    }
}

/// Loads one 64-byte big-endian SHA-256 block at `ptr` and compresses it.
///
/// # Safety
/// Caller must guarantee `ptr` is valid for reading 64 bytes and CPU supports
/// `sha`, `sse4.1`, and `ssse3`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1,ssse3")]
#[inline]
unsafe fn compress_block(
    state0: &mut __m128i,
    state1: &mut __m128i,
    ptr: *const u8,
    shuf_mask: __m128i,
) {
    // SAFETY: Caller guarantees 64 readable bytes at `ptr` and SHA-NI support.
    unsafe {
        let p = ptr.cast::<__m128i>();
        let msg0 = _mm_shuffle_epi8(_mm_loadu_si128(p), shuf_mask);
        let msg1 = _mm_shuffle_epi8(_mm_loadu_si128(p.add(1)), shuf_mask);
        let msg2 = _mm_shuffle_epi8(_mm_loadu_si128(p.add(2)), shuf_mask);
        let msg3 = _mm_shuffle_epi8(_mm_loadu_si128(p.add(3)), shuf_mask);
        compress_vectors(state0, state1, msg0, msg1, msg2, msg3);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1,ssse3")]
#[inline]
unsafe fn initial_state() -> (__m128i, __m128i, __m128i) {
    // SAFETY: Caller guarantees `sha`, `sse4.1`, `ssse3`.
    let state0 = _mm_set_epi32(
        0x6a09_e667u32 as i32,
        0xbb67_ae85u32 as i32,
        0x510e_527fu32 as i32,
        0x9b05_688cu32 as i32,
    );
    let state1 = _mm_set_epi32(
        0x3c6e_f372u32 as i32,
        0xa54f_f53au32 as i32,
        0x1f83_d9abu32 as i32,
        0x5be0_cd19u32 as i32,
    );
    let shuf_mask = _mm_set_epi64x(0x0c0d_0e0f_0809_0a0b_i64, 0x0405_0607_0001_0203_i64);
    (state0, state1, shuf_mask)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1,ssse3")]
#[inline]
unsafe fn feed_all_and_finalize_regs(data: &[u8]) -> (__m128i, __m128i, __m128i) {
    // SAFETY: All pointer arithmetic stays strictly within `data` or the 64-byte stack buffer.
    unsafe {
        let (mut state0, mut state1, shuf_mask) = initial_state();
        let len = data.len();
        let mut offset = 0usize;
        let base = data.as_ptr();
        while offset + 64 <= len {
            compress_block(&mut state0, &mut state1, base.add(offset), shuf_mask);
            offset += 64;
        }
        let rem = len - offset;
        let mut block = [0u8; 64];
        if rem > 0 {
            core::ptr::copy_nonoverlapping(base.add(offset), block.as_mut_ptr(), rem);
        }
        block[rem] = 0x80;
        let bit_len = (len as u64).wrapping_mul(8);
        if rem < 56 {
            block[56..64].copy_from_slice(&bit_len.to_be_bytes());
            compress_block(&mut state0, &mut state1, block.as_ptr(), shuf_mask);
        } else {
            compress_block(&mut state0, &mut state1, block.as_ptr(), shuf_mask);
            block = [0u8; 64];
            block[56..64].copy_from_slice(&bit_len.to_be_bytes());
            compress_block(&mut state0, &mut state1, block.as_ptr(), shuf_mask);
        }
        (state0, state1, shuf_mask)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1,ssse3")]
#[inline]
unsafe fn store_state(state0: __m128i, state1: __m128i, shuf_mask: __m128i) -> [u8; 32] {
    // SAFETY: `out` is a 32-byte local array; two unaligned 16-byte stores fill `[0..32]`.
    unsafe {
        // state0 = [A, B, E, F], state1 = [C, D, G, H]
        // unpackhi(state0, state1) = [C, D, A, B] -> shuffle(0xB1) = [D, C, B, A]
        // unpacklo(state0, state1) = [G, H, E, F] -> shuffle(0xB1) = [H, G, F, E]
        let abcd = _mm_shuffle_epi32(_mm_unpackhi_epi64(state0, state1), 0xB1);
        let efgh = _mm_shuffle_epi32(_mm_unpacklo_epi64(state0, state1), 0xB1);
        let mut out = [0u8; 32];
        let p = out.as_mut_ptr().cast::<__m128i>();
        _mm_storeu_si128(p, _mm_shuffle_epi8(abcd, shuf_mask));
        _mm_storeu_si128(p.add(1), _mm_shuffle_epi8(efgh, shuf_mask));
        out
    }
}

/// Computes `SHA256(data)` using hardware x86-64 SHA-NI instructions.
///
/// # Safety
/// Caller must verify `has_shani()` is true before calling.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1,ssse3")]
pub(crate) unsafe fn sha256_shani(data: &[u8]) -> [u8; 32] {
    // SAFETY: Caller guarantees SHA-NI support.
    unsafe {
        let (state0, state1, shuf_mask) = feed_all_and_finalize_regs(data);
        store_state(state0, state1, shuf_mask)
    }
}

/// Computes `SHA256(SHA256(data))` with the intermediate 32-byte digest kept
/// entirely inside XMM registers (zero FFI, zero intermediate stack spill).
///
/// # Safety
/// Caller must verify `has_shani()` is true before calling.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1,ssse3")]
pub(crate) unsafe fn hash256_shani(data: &[u8]) -> [u8; 32] {
    // SAFETY: Caller guarantees SHA-NI support.
    unsafe {
        let (s0, s1, shuf_mask) = feed_all_and_finalize_regs(data);
        // Feed first digest `[A, B, C, D]` and `[E, F, G, H]` directly as host-endian
        // message schedule vectors for the second 64-byte SHA-256 block (len = 256 bits).
        let msg0 = _mm_shuffle_epi32(_mm_unpackhi_epi64(s0, s1), 0xB1);
        let msg1 = _mm_shuffle_epi32(_mm_unpacklo_epi64(s0, s1), 0xB1);
        let msg2 = _mm_set_epi32(0, 0, 0, 0x8000_0000u32 as i32);
        let msg3 = _mm_set_epi32(256, 0, 0, 0);

        let (mut out0, mut out1, _) = initial_state();
        compress_vectors(&mut out0, &mut out1, msg0, msg1, msg2, msg3);
        store_state(out0, out1, shuf_mask)
    }
}

/// Safe runtime-dispatched hardware SHA-NI `SHA256(data)`.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn try_sha256_shani(data: &[u8]) -> Option<[u8; 32]> {
    if has_shani() {
        // SAFETY: `has_shani()` verified `sha`, `sse4.1`, and `ssse3`.
        Some(unsafe { sha256_shani(data) })
    } else {
        None
    }
}

/// Safe runtime-dispatched hardware SHA-NI register-fused `SHA256(SHA256(data))`.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn try_hash256_shani(data: &[u8]) -> Option<[u8; 32]> {
    if has_shani() {
        // SAFETY: `has_shani()` verified `sha`, `sse4.1`, and `ssse3`.
        Some(unsafe { hash256_shani(data) })
    } else {
        None
    }
}

/// Computes `SHA256(SHA256(concat(chunks)))` with the intermediate 32-byte digest
/// kept entirely inside XMM registers (zero FFI, zero heap buffer).
///
/// # Safety
/// Caller must verify `has_shani()` is true before calling.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1,ssse3")]
pub(crate) unsafe fn hash256_chunks_shani(chunks: &[&[u8]]) -> [u8; 32] {
    // SAFETY: All pointer reads/writes stay within each chunk or the 64-byte stack buffer.
    unsafe {
        let (mut state0, mut state1, shuf_mask) = initial_state();
        let mut block = [0u8; 64];
        let mut buf_len = 0usize;
        let mut total_len = 0u64;

        for &chunk in chunks {
            total_len = total_len.wrapping_add(chunk.len() as u64);
            let mut offset = 0usize;
            if buf_len > 0 {
                let need = 64 - buf_len;
                let take = need.min(chunk.len());
                block[buf_len..buf_len + take].copy_from_slice(&chunk[..take]);
                buf_len += take;
                offset = take;
                if buf_len == 64 {
                    compress_block(&mut state0, &mut state1, block.as_ptr(), shuf_mask);
                    buf_len = 0;
                }
            }
            while offset + 64 <= chunk.len() {
                compress_block(
                    &mut state0,
                    &mut state1,
                    chunk.as_ptr().add(offset),
                    shuf_mask,
                );
                offset += 64;
            }
            let rem = chunk.len() - offset;
            if rem > 0 {
                block[..rem].copy_from_slice(&chunk[offset..]);
                buf_len = rem;
            }
        }

        block[buf_len] = 0x80;
        let bit_len = total_len.wrapping_mul(8);
        if buf_len < 56 {
            block[buf_len + 1..56].fill(0);
            block[56..64].copy_from_slice(&bit_len.to_be_bytes());
            compress_block(&mut state0, &mut state1, block.as_ptr(), shuf_mask);
        } else {
            block[buf_len + 1..64].fill(0);
            compress_block(&mut state0, &mut state1, block.as_ptr(), shuf_mask);
            block = [0u8; 64];
            block[56..64].copy_from_slice(&bit_len.to_be_bytes());
            compress_block(&mut state0, &mut state1, block.as_ptr(), shuf_mask);
        }

        let msg0 = _mm_shuffle_epi32(_mm_unpackhi_epi64(state0, state1), 0xB1);
        let msg1 = _mm_shuffle_epi32(_mm_unpacklo_epi64(state0, state1), 0xB1);
        let msg2 = _mm_set_epi32(0, 0, 0, 0x8000_0000u32 as i32);
        let msg3 = _mm_set_epi32(256, 0, 0, 0);

        let (mut out0, mut out1, _) = initial_state();
        compress_vectors(&mut out0, &mut out1, msg0, msg1, msg2, msg3);
        store_state(out0, out1, shuf_mask)
    }
}

/// Safe runtime-dispatched hardware SHA-NI register-fused `SHA256(SHA256(concat(chunks)))`.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn try_hash256_chunks_shani(chunks: &[&[u8]]) -> Option<[u8; 32]> {
    if has_shani() {
        // SAFETY: `has_shani()` verified `sha`, `sse4.1`, and `ssse3`.
        Some(unsafe { hash256_chunks_shani(chunks) })
    } else {
        None
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    #[test]
    fn shani_chunks_match_ring_across_boundaries() {
        if !has_shani() {
            return;
        }
        let pattern: Vec<u8> = (0..300).map(|i| ((i * 53 + 17) & 0xFF) as u8).collect();
        for len in [
            0usize, 1, 32, 54, 55, 56, 63, 64, 65, 119, 120, 127, 128, 255, 300,
        ] {
            let data = &pattern[..len];
            let ring_sha = ring::digest::digest(&ring::digest::SHA256, data);
            let ring_h256 = ring::digest::digest(&ring::digest::SHA256, ring_sha.as_ref());
            let splits: &[Vec<&[u8]>] = &[
                vec![],
                vec![data],
                vec![&data[..len / 2], &data[len / 2..]],
                vec![
                    &data[..len / 3],
                    &data[len / 3..(2 * len) / 3],
                    &data[(2 * len) / 3..],
                ],
                vec![
                    &[],
                    &data[..len.min(5)],
                    &data[len.min(5)..len.min(64)],
                    &[],
                    &data[len.min(64)..],
                ],
            ];
            for (i, chunks) in splits.iter().enumerate() {
                if i == 0 && len != 0 {
                    continue;
                }
                // SAFETY: `has_shani()` checked above.
                let fast = unsafe { hash256_chunks_shani(chunks) };
                assert_eq!(
                    fast.as_slice(),
                    ring_h256.as_ref(),
                    "hash256_chunks mismatch at len={len} split={i}"
                );
            }
        }
    }

    #[test]
    fn shani_matches_ring_across_all_block_boundaries() {
        if !has_shani() {
            return;
        }
        for len in (0..=260).chain([511, 512, 513, 1024, 4096]) {
            let data: Vec<u8> = (0..len).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
            let ring_sha = ring::digest::digest(&ring::digest::SHA256, &data);
            let ring_h256 = ring::digest::digest(&ring::digest::SHA256, ring_sha.as_ref());
            // SAFETY: `has_shani()` checked above.
            let (fast_sha, fast_h256) = unsafe { (sha256_shani(&data), hash256_shani(&data)) };
            assert_eq!(
                fast_sha.as_slice(),
                ring_sha.as_ref(),
                "sha256 mismatch at len={len}"
            );
            assert_eq!(
                fast_h256.as_slice(),
                ring_h256.as_ref(),
                "hash256 mismatch at len={len}"
            );
        }
    }
}
