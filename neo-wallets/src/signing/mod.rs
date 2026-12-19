//! Unified, policy-bound signing service contracts.
//!
//! This module separates authenticated authorization, persistent replay and
//! quota state, and provider execution. It intentionally exposes no production
//! shortcut for arbitrary blind signing.

pub mod authorizer;
pub mod config;
mod durable_store;
mod error;
/// Cross-platform hardware-backed non-exportable P-256 signing key roots.
pub mod hardware_key;
/// Native Windows CNG TPM 2.0 / Microsoft Pluton P-256 hardware key provider.
#[cfg(all(windows, feature = "windows-tpm"))]
pub mod hardware_key_windows;
mod policy;
/// AI-Agent session-key policy engine with P-256 Passkey escalation and audit chain.
pub mod policy_vault;
mod remote;
/// Phase 9 (F14): the only `reqwest` consumer in this crate. Gated behind the
/// default-on `remote` feature so a core-only build (`--no-default-features`)
/// links no TLS stack; the wire vocabulary in [`remote`] stays unconditional.
#[cfg(feature = "remote")]
mod remote_client;
pub mod scripts;
mod service;
mod state;
mod store;
/// Distributed single-share-per-node DKLs23 P-256 MPC-TSS [`SignerProvider`].
#[cfg(all(feature = "signer-server", feature = "tss", feature = "remote"))]
pub mod tss_provider;
mod types;
/// Shared physical double-sign high-watermark protection ledger.
pub mod watermark;

#[cfg(test)]
mod memory_store;
#[cfg(test)]
mod tests;

pub use authorizer::{
    AccountSignature, AuthorizationLimits, SIGNATURE_LENGTH, SignerRequest,
    TransactionAuthorizationError, TransactionAuthorizer, TransactionChainQuery, TransactionSigner,
};
pub use config::{
    Pkcs11ProviderSection, RemoteAttestationPolicySection, RemoteSignerSection, RemoteTssSection,
    SignerKeySection, SignerProviderKind, SignerProviderSection, SignerServiceSection,
    TssPartyEndpointSection,
};
pub use durable_store::DurableSigningStore;
pub use error::{SIGN_ERROR_SCHEMA_VERSION, SignError, SignErrorCode, SignResult};
pub use hardware_key::{
    HardwareKeyCapabilities, HardwareKeyKind, HardwareKeyProvider, probe_hardware_key_roots,
};
#[cfg(all(windows, feature = "windows-tpm"))]
pub use hardware_key_windows::WindowsCngTpmProvider;
pub use policy::{PolicyDecision, PolicyLimits, PolicySelector, QuotaReservation, SigningPolicy};
pub use policy_vault::{
    PasskeyApproval, PolicyVault, SessionPolicy, VaultAuditRecord, VaultDecision, VaultRequest,
    build_approval_challenge, verify_audit_records,
};
pub use remote::{
    AttestationChallenge, AttestationEvidence, AttestationExpectations, CollateralStatus,
    REMOTE_SIGNER_PROTOCOL_VERSION, RejectingAttestationVerifier, RemoteAttestationVerifier,
    RemoteKeyInfoResponse, RemoteOperationQuery, RemoteOperationStatus, RemoteSignDispatchResult,
    RemoteSignRejection, RemoteSignRequest, RemoteSignResponse, RemoteSignerTransport, TcbStatus,
    VerifiedAttestation, now_unix_ms, validate_remote_schema,
};
#[cfg(feature = "remote")]
pub use remote_client::{
    MtlsRemoteSignerTransport, RemoteSignerProvider, build_pinned_mtls_client,
    validate_remote_provider_config,
};
pub use scripts::signature_invocation;
pub use scripts::witness_from_signature;
pub use service::{
    AuthorizedSignRequest, DefaultSignerService, ProviderOperationStatus, SignerProvider,
    SignerProviderRegistry, SignerService, SigningDeadlineRegistry, TrustedSignerClient,
};
pub use store::{
    AuditOutcome, BeginSigningOutcome, BeginSigningRequest, PersistedSigningOperation,
    SigningAuditEvent, SigningRequestState, SigningRequestStatus, SigningStore,
};
#[cfg(all(feature = "signer-server", feature = "tss", feature = "remote"))]
pub use tss_provider::{RemoteTssProviderConfig, RemoteTssSigningProvider};
pub use types::{
    ALGORITHM_ECDSA_P256_SHA256, AuthenticatedContext, DigestAlgorithm, FrozenSignIntent,
    IdempotencyInfo, KeyInfo, KeyRef, ProtocolContext, ProviderCapabilities,
    ProviderOutcomeProvenance, ProviderSignature, SIGNING_SCHEMA_VERSION, SecurityLevel,
    SignPayload, SignPurpose, SignRequest, SignResponse, SigningKeyBinding, SigningKeyResolver,
};
pub use watermark::{
    DoubleSignError, DoubleSignGuard, WatermarkSlot, anchor_consensus_floor_with_quorum_signatures,
};
