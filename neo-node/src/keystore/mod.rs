//! Node keystore, signing providers, wallet providers, HSM/TEE adapters, and watermark reconciliation.

#[cfg(feature = "hsm")]
pub(crate) mod hsm_integration;
pub(crate) mod signing_provider;
#[cfg(feature = "tee")]
pub(crate) mod tee_integration;
pub(crate) mod wallet_provider;
pub(crate) mod watermark_reconcile;
