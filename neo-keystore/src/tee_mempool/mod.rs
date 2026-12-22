//! TEE-protected mempool with fair transaction ordering
//!
//! This module implements a fair ordering policy to prevent MEV attacks.
//!
//! ## Privacy Mode Phase A: encrypted contents (strictly opt-in)
//!
//! - **crypto**: content-encryption engine — AEAD payload sealing plus
//!   KEM-style data-key encapsulation (simulated committee epoch key, or the
//!   rollback-floor-guarded enclave sealing key)
//! - **batcher**: Contract-based transaction batching (Solana-inspired)
//! - **fair_ordering**: Fair transaction ordering for MEV prevention
//! - **pool**: Core TEE mempool implementation with the
//!   `Encrypted -> Resolved | Rejected` decrypt-stage state machine
//!
//! Simulation caveat: under the `simulation` feature the encrypted mempool
//! is interface and flow verification only — host-side encryption provides
//! no real enclave isolation guarantees. Production requires a real TEE
//! path. Phase A covers the "encrypted intake -> TEE decrypt -> ordered hash
//! table" link only.

#[cfg(test)]
mod batcher;
mod crypto;
mod fair_ordering;
mod pool;
mod relay;
mod threshold;

#[cfg(test)]
pub use batcher::{ContractBatchScheduler, ExecBatch, SchedulingMetrics};
pub use crypto::{
    CIPHERTEXT_VERSION, MODE_COMMITTEE_KEY, MODE_ML_KEM_768, MODE_TEE_SEALED_KEY,
    TEE_SEALED_EPOCH_ID,
};
pub use crypto::{
    CommitteeEpochKey, ContentCipher, KeyEncapsulation, MempoolCiphertext, MlKem768KemKey,
};
pub use fair_ordering::FairOrderingPolicy;
#[cfg(test)]
pub use pool::ContentState;
pub use pool::{
    ContentEncryptionConfig, EncryptionMode, ResolveSummary, TeeMempool, TeeMempoolConfig,
};
pub use relay::{EpochShareGrant, PrivacyRelayEnvelope, ThresholdShareCollector};
pub use threshold::EpochKeyShare;
