use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Supported elliptic curves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ECCurve {
    /// NIST P-256 curve (secp256r1) - Neo's primary curve
    Secp256r1,
    /// Bitcoin's curve (secp256k1)
    Secp256k1,
    /// Ed25519 curve for `EdDSA`
    Ed25519,
}

impl ECCurve {
    /// Returns the secp256r1 curve (Neo's default).
    #[must_use]
    pub const fn secp256r1() -> Self {
        Self::Secp256r1
    }

    /// Returns the secp256k1 curve.
    #[must_use]
    pub const fn secp256k1() -> Self {
        Self::Secp256k1
    }

    /// Returns the Ed25519 curve.
    #[must_use]
    pub const fn ed25519() -> Self {
        Self::Ed25519
    }

    /// Returns the compressed public key size for this curve.
    #[must_use]
    pub const fn compressed_size(&self) -> usize {
        match self {
            Self::Secp256r1 | Self::Secp256k1 => 33,
            Self::Ed25519 => 32,
        }
    }

    /// Returns the uncompressed public key size for this curve.
    #[must_use]
    pub const fn uncompressed_size(&self) -> usize {
        match self {
            Self::Secp256r1 | Self::Secp256k1 => 65,
            Self::Ed25519 => 32, // Ed25519 doesn't have uncompressed format
        }
    }
}

impl PartialOrd for ECCurve {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ECCurve {
    fn cmp(&self, other: &Self) -> Ordering {
        (*self as u8).cmp(&(*other as u8))
    }
}
