//! Post-quantum detached signature verification for Neo N3 `CryptoLib` (`HF_Iara`).
//!
//! Pure safe Rust (`#![forbid(unsafe_code)]`) implementations matching official
//! Neo `v3.11.6` `Neo.Cryptography.PostQuantum`:
//! - [`verify_falcon_padded_1024`]: Falcon-1024 with canonical zero padding
//!   (`pubkey = 1,793 B`, `signature = 1,280 B`)
//! - [`verify_sqisign_i`]: SQIsign-I (`p324_3`) restricted to direct basis hints
//!   (`pubkey = 83 B`, `signature = 200 B`)
//! - [`verify_uov_is_pkc`]: compressed UOV-Is-pkc `OV(16, 160, 64)`
//!   (`pubkey = 66,576 B`, `signature = 96 B`)

pub mod falcon_1024;
pub mod sqisign_i;
pub mod uov_is_pkc;

pub use falcon_1024::{
    FALCON_1024_PUBLIC_KEY_LEN, FALCON_1024_SIGNATURE_LEN, verify_falcon_padded_1024,
};
pub use sqisign_i::{SQISIGN_I_PUBLIC_KEY_LEN, SQISIGN_I_SIGNATURE_LEN, verify_sqisign_i};
pub use uov_is_pkc::{UOV_IS_PKC_PUBLIC_KEY_LEN, UOV_IS_PKC_SIGNATURE_LEN, verify_uov_is_pkc};
