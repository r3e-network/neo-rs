#![deny(unsafe_code)]
//! Hardware-backed and isolated signing backends for `neo-rs`.
//!
//! Extracted from `neo-wallets` so the wallet core stays lightweight (no
//! HSM/TEE/TPM/TSS/mTLS-server/gRPC dependencies):
//!
//! * [`hardware_key`]: cross-platform hardware key root trait & probes.
//! * [`hardware_key_windows`] (feature `windows-tpm`): Windows CNG TPM 2.0 / Pluton P-256.
//! * [`hsm`] (feature `hsm`): Ledger & PKCS#11 HSM signing.
//! * [`tee`] (feature `tee`): SGX/TDX/SEV-SNP/Nitro/Azure/GCP/CCA/Software TEE backends.
//! * [`tss`] (feature `tss`): DKLs23 P-256 threshold signing primitives.
//! * [`signer_server`] (feature `signer-server`): mTLS remote signer & `SignClient` gRPC server.
//! * [`tss_provider`] (features `signer-server`, `tss`): remote MPC-TSS `SignerProvider`.

/// Cross-platform hardware-backed non-exportable P-256 signing key roots.
pub mod hardware_key;
/// Native Windows CNG TPM 2.0 / Microsoft Pluton P-256 hardware key provider.
#[cfg(all(windows, feature = "windows-tpm"))]
pub mod hardware_key_windows;
/// Hardware Security Module signing (Ledger / PKCS#11) (feature `hsm`).
#[cfg(feature = "hsm")]
pub mod hsm;
/// Outbound SecureSign workload-HMAC gRPC client (feature `securesign-grpc`).
#[cfg(feature = "securesign-grpc")]
pub mod securesign;
/// Dedicated mTLS remote signer reference service (feature `signer-server`).
#[cfg(feature = "signer-server")]
#[forbid(unsafe_code)]
pub mod signer_server;
/// Unified external signer client, policy, double-sign watermark, and routing services.
pub mod signing;
/// TEE sealing, attestation, wallet and fair-ordering support (feature `tee`).
#[cfg(feature = "tee")]
pub mod tee;
/// Confidential encrypted mempool and fair-ordering batcher (feature `tee`).
#[cfg(feature = "tee")]
#[cfg_attr(not(test), allow(dead_code, unreachable_pub))]
pub mod tee_mempool;
/// TEE enclave/mempool runtime orchestration (feature `tee`).
#[cfg(feature = "tee")]
pub mod tee_runtime;
/// Distributed ECDSA P-256 (`secp256r1`) threshold signing (MPC-TSS, feature `tss`).
#[cfg(feature = "tss")]
pub mod tss;
/// Distributed single-share-per-node DKLs23 P-256 MPC-TSS `SignerProvider`.
#[cfg(all(feature = "signer-server", feature = "tss", feature = "remote"))]
pub mod tss_provider;

pub use hardware_key::{
    HardwareKeyCapabilities, HardwareKeyKind, HardwareKeyProvider, probe_hardware_key_roots,
};
#[cfg(all(windows, feature = "windows-tpm"))]
pub use hardware_key_windows::WindowsCngTpmProvider;
pub use signing::{
    ALGORITHM_ECDSA_P256_SHA256, AccountSignature, AuthenticatedContext, AuthorizationLimits,
    AuthorizedSignRequest, BeginSigningOutcome, BeginSigningRequest, DefaultSignerService,
    DigestAlgorithm, DurableSigningStore, FrozenSignIntent, IdempotencyInfo, KeyInfo, KeyRef,
    PersistedSigningOperation, PolicyDecision, PolicyLimits, PolicySelector, ProtocolContext,
    ProviderCapabilities, ProviderOperationStatus, ProviderOutcomeProvenance, ProviderSignature,
    QuotaReservation, SIGNING_SCHEMA_VERSION, SecurityLevel, SignError, SignErrorCode, SignPayload,
    SignPurpose, SignRequest, SignResponse, SignResult, SignerProvider, SignerProviderRegistry,
    SignerRequest, SignerService, SigningAuditEvent, SigningDeadlineRegistry, SigningKeyBinding,
    SigningKeyResolver, SigningPolicy, SigningRequestState, SigningRequestStatus, SigningStore,
    TransactionAuthorizationError, TransactionAuthorizer, TransactionChainQuery, TransactionSigner,
    TrustedSignerClient,
};
#[cfg(all(feature = "signer-server", feature = "tss", feature = "remote"))]
pub use tss_provider::{RemoteTssProviderConfig, RemoteTssSigningProvider};
