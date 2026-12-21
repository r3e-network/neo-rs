//! `t-of-n` Shamir Secret Sharing over `GF(256)` for [`CommitteeEpochKey`].
//!
//! Uses the AES finite field $\mathbb{F}_2[x] / (x^8 + x^4 + x^3 + x + 1)$ (`0x11b`)
//! with table-free constant-flow multiplication and Fermat multiplicative inverse
//! ($a^{-1} = a^{254}$) so reconstructing a 32-byte committee epoch secret avoids
//! cache-timing lookup tables and requires zero `unsafe` code.

use super::crypto::CommitteeEpochKey;
use crate::tee::error::{TeeError, TeeResult};
use neo_primitives::random;
use std::collections::BTreeSet;
use std::fmt;
use zeroize::Zeroizing;

/// Irreducible AES polynomial $x^8 + x^4 + x^3 + x + 1$ with leading term dropped.
const GF256_POLY: u8 = 0x1b;

/// One committee member's Shamir share of a 32-byte [`CommitteeEpochKey`].
#[derive(Clone)]
pub struct EpochKeyShare {
    /// Epoch identifier this share belongs to.
    pub epoch_id: u64,
    /// Non-zero 1-based evaluation coordinate (`1..=total`).
    pub index: u8,
    /// Minimum number of shares required to reconstruct the epoch key.
    pub threshold: u8,
    /// Total number of shares issued for this epoch.
    pub total: u8,
    /// Secret share bytes (zeroized on drop, redacted in `Debug`).
    pub value: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for EpochKeyShare {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EpochKeyShare")
            .field("epoch_id", &self.epoch_id)
            .field("index", &self.index)
            .field("threshold", &self.threshold)
            .field("total", &self.total)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Multiply two elements in `GF(256)` modulo `0x11b` without lookup tables.
#[inline]
const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut acc = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            acc ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= GF256_POLY;
        }
        b >>= 1;
        i += 1;
    }
    acc
}

/// Compute `a^254` in `GF(256)`, which equals `a^{-1}` for all non-zero `a`.
#[inline]
const fn gf_inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    // 254 = 128 + 64 + 32 + 16 + 8 + 4 + 2.
    let mut base = a;
    let mut acc = 1u8;
    let mut bit = 0;
    while bit < 8 {
        if bit > 0 {
            acc = gf_mul(acc, base);
        }
        base = gf_mul(base, base);
        bit += 1;
    }
    acc
}

/// Evaluate polynomial `coeffs[0] + coeffs[1]*x + ... + coeffs[d]*x^d` at `x`.
fn eval_poly(coeffs: &[u8], x: u8) -> u8 {
    let mut acc = 0u8;
    for &c in coeffs.iter().rev() {
        acc = gf_mul(acc, x) ^ c;
    }
    acc
}

/// Lagrange interpolation at `x = 0` over distinct non-zero points `(xs[i], ys[i])`.
fn lagrange_at_zero(xs: &[u8], ys: &[u8]) -> u8 {
    let mut secret = 0u8;
    for i in 0..xs.len() {
        let xi = xs[i];
        let mut num = 1u8;
        let mut den = 1u8;
        for (j, &xj) in xs.iter().enumerate() {
            if i == j {
                continue;
            }
            // Evaluating L_i(0) = prod_{j != i} x_j / (x_j ^ x_i).
            num = gf_mul(num, xj);
            den = gf_mul(den, xj ^ xi);
        }
        let basis = gf_mul(num, gf_inv(den));
        secret ^= gf_mul(ys[i], basis);
    }
    secret
}

impl CommitteeEpochKey {
    /// Split this epoch secret into `total` Shamir shares requiring any
    /// `threshold` distinct shares to reconstruct (`1 <= threshold <= total <= 255`).
    pub fn split_into_shares(&self, threshold: u8, total: u8) -> TeeResult<Vec<EpochKeyShare>> {
        if threshold == 0 || total == 0 || threshold > total {
            return Err(TeeError::Other(format!(
                "invalid threshold parameters: threshold={threshold}, total={total} (expected 1 <= t <= n <= 255)"
            )));
        }

        let secret = self.public_key();
        let degree = usize::from(threshold) - 1;
        let mut share_bytes: Vec<Zeroizing<[u8; 32]>> = (0..usize::from(total))
            .map(|_| Zeroizing::new([0u8; 32]))
            .collect();
        let mut coeffs = Zeroizing::new(vec![0u8; degree + 1]);

        for (byte_idx, &secret_byte) in secret.iter().enumerate() {
            coeffs[0] = secret_byte;
            if degree > 0 {
                let rand_buf = random::random_array::<256>();
                coeffs[1..].copy_from_slice(&rand_buf[..degree]);
            }
            for (slot, out) in share_bytes.iter_mut().enumerate() {
                let x = (slot + 1) as u8;
                out[byte_idx] = eval_poly(&coeffs, x);
            }
        }

        Ok(share_bytes
            .into_iter()
            .enumerate()
            .map(|(slot, value)| EpochKeyShare {
                epoch_id: self.epoch_id(),
                index: (slot + 1) as u8,
                threshold,
                total,
                value,
            })
            .collect())
    }

    /// Reconstruct a [`CommitteeEpochKey`] from at least `threshold` valid,
    /// distinct, same-epoch Shamir shares using Lagrange interpolation at `0`.
    pub fn combine_shares(shares: &[EpochKeyShare]) -> TeeResult<Self> {
        let Some(first) = shares.first() else {
            return Err(TeeError::Other(
                "cannot combine empty threshold share slice".to_string(),
            ));
        };
        if first.threshold == 0 || first.total == 0 || first.threshold > first.total {
            return Err(TeeError::Other(format!(
                "invalid share threshold metadata: {}/{}",
                first.threshold, first.total
            )));
        }

        let mut seen = BTreeSet::new();
        let mut selected: Vec<&EpochKeyShare> = Vec::with_capacity(usize::from(first.threshold));
        for share in shares {
            if share.epoch_id != first.epoch_id {
                return Err(TeeError::Other(format!(
                    "cross-epoch share rejected: expected epoch {}, got {}",
                    first.epoch_id, share.epoch_id
                )));
            }
            if share.threshold != first.threshold || share.total != first.total {
                return Err(TeeError::Other(
                    "mismatched threshold/total metadata across shares".to_string(),
                ));
            }
            if share.index == 0 || share.index > first.total {
                return Err(TeeError::Other(format!(
                    "invalid share index {} (expected 1..={})",
                    share.index, first.total
                )));
            }
            if !seen.insert(share.index) {
                return Err(TeeError::Other(format!(
                    "duplicate share index {}",
                    share.index
                )));
            }
            if selected.len() < usize::from(first.threshold) {
                selected.push(share);
            }
        }

        if selected.len() < usize::from(first.threshold) {
            return Err(TeeError::Other(format!(
                "insufficient shares: need {}, got {}",
                first.threshold,
                selected.len()
            )));
        }

        let xs: Vec<u8> = selected.iter().map(|s| s.index).collect();
        let mut ys = Zeroizing::new(vec![0u8; selected.len()]);
        let mut recovered = Zeroizing::new([0u8; 32]);
        for byte_idx in 0..32 {
            for (slot, share) in selected.iter().enumerate() {
                ys[slot] = share.value[byte_idx];
            }
            recovered[byte_idx] = lagrange_at_zero(&xs, &ys);
        }

        Ok(Self::from_secret(first.epoch_id, *recovered))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tee_mempool::{ContentCipher, KeyEncapsulation};

    #[test]
    fn gf256_inv_matches_identity_for_all_nonzero_elements() {
        for a in 1u8..=255 {
            assert_eq!(gf_mul(a, gf_inv(a)), 1, "inverse failed for {a}");
        }
    }

    #[test]
    fn shamir_3_of_5_reconstructs_exact_key_for_every_subset_and_decrypts_envelope() {
        let key = CommitteeEpochKey::generate(42);
        let expected = key.public_key();
        let shares = key.split_into_shares(3, 5).expect("split 3-of-5");
        assert_eq!(shares.len(), 5);

        // Secret bytes must not leak in Debug formatting.
        let dbg = format!("{:?}", shares[0]);
        assert!(dbg.contains("<redacted>"));

        // Every 3-share combination out of 5 reconstructs the identical epoch key.
        for i in 0..5 {
            for j in (i + 1)..5 {
                for k in (j + 1)..5 {
                    let subset = [shares[i].clone(), shares[j].clone(), shares[k].clone()];
                    let recovered = CommitteeEpochKey::combine_shares(&subset).expect("combine");
                    assert_eq!(recovered.epoch_id(), 42);
                    assert_eq!(recovered.public_key(), expected);
                }
            }
        }

        // End-to-end AEAD envelope open with threshold-reconstructed key.
        let tx_hash = [0x7Au8; 32];
        let enc_kem = KeyEncapsulation::CommitteeKey(key);
        let envelope = ContentCipher::seal(b"secret-tx-payload", &tx_hash, &enc_kem).expect("seal");
        let combined = CommitteeEpochKey::combine_shares(&[
            shares[1].clone(),
            shares[3].clone(),
            shares[4].clone(),
        ])
        .expect("combine");
        let dec_kem = KeyEncapsulation::CommitteeKey(combined);
        let opened = ContentCipher::open(&envelope, &tx_hash, &dec_kem).expect("open");
        assert_eq!(opened.as_slice(), b"secret-tx-payload");
    }

    #[test]
    fn shamir_rejects_insufficient_duplicate_cross_epoch_and_invalid_params() {
        let key = CommitteeEpochKey::generate(7);
        assert!(key.split_into_shares(0, 3).is_err());
        assert!(key.split_into_shares(4, 3).is_err());
        assert!(key.split_into_shares(0, 0).is_err());

        let shares = key.split_into_shares(3, 5).expect("split");
        // Insufficient (2 < 3)
        assert!(CommitteeEpochKey::combine_shares(&shares[..2]).is_err());
        // Empty
        assert!(CommitteeEpochKey::combine_shares(&[]).is_err());
        // Duplicate index
        assert!(
            CommitteeEpochKey::combine_shares(&[
                shares[0].clone(),
                shares[0].clone(),
                shares[1].clone(),
            ])
            .is_err()
        );
        // Zero index
        let mut zero_idx = shares[0].clone();
        zero_idx.index = 0;
        assert!(
            CommitteeEpochKey::combine_shares(&[zero_idx, shares[1].clone(), shares[2].clone()])
                .is_err()
        );
        // Cross-epoch mix
        let mut other_epoch = shares[2].clone();
        other_epoch.epoch_id = 8;
        assert!(
            CommitteeEpochKey::combine_shares(&[shares[0].clone(), shares[1].clone(), other_epoch])
                .is_err()
        );
    }

    #[test]
    fn shamir_1_of_1_and_5_of_5_round_trip() {
        let k1 = CommitteeEpochKey::generate(1);
        let s1 = k1.split_into_shares(1, 1).expect("1-of-1");
        assert_eq!(
            CommitteeEpochKey::combine_shares(&s1).unwrap().public_key(),
            k1.public_key()
        );

        let k5 = CommitteeEpochKey::generate(2);
        let s5 = k5.split_into_shares(5, 5).expect("5-of-5");
        assert!(CommitteeEpochKey::combine_shares(&s5[..4]).is_err());
        assert_eq!(
            CommitteeEpochKey::combine_shares(&s5).unwrap().public_key(),
            k5.public_key()
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_gf256_inverse_identity_all_nonzero() {
        let a: u8 = kani::any();
        kani::assume(a != 0);
        assert_eq!(gf_mul(a, gf_inv(a)), 1);
    }

    #[kani::proof]
    fn prove_gf256_mul_commutative_and_zero_annihilation() {
        let a: u8 = kani::any();
        let b: u8 = kani::any();
        assert_eq!(gf_mul(a, b), gf_mul(b, a));
        assert_eq!(gf_mul(a, 0), 0);
        assert_eq!(gf_mul(0, b), 0);
        assert_eq!(gf_mul(a, 1), a);
    }
}
