//! HSM Signer abstraction

mod hsm_signer;

#[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
pub(crate) use hsm_signer::DeviceState;
pub use hsm_signer::{HsmKeyInfo, HsmSigner, normalize_public_key, script_hash_from_public_key};
