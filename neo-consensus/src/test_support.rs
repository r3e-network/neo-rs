//! Fixtures shared by the unit-test modules of this crate.

use crate::ValidatorInfo;
use neo_cryptography::{ECCurve, ECPoint};
use neo_primitives::UInt160;

/// Builds `count` validators with placeholder keys, indexed from zero.
pub(crate) fn create_test_validators(count: usize) -> Vec<ValidatorInfo> {
    (0..count)
        .map(|i| ValidatorInfo {
            index: i as u8,
            public_key: ECPoint::infinity(ECCurve::Secp256r1),
            script_hash: UInt160::zero(),
        })
        .collect()
}
