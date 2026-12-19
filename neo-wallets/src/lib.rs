#![deny(unsafe_code)]
//! Wallet primitives and account management.
//!
//! This crate hosts the wallet layer extracted from `neo-core`:
//!
//! * BIP-32 key paths ([`bip32`]) and BIP-39 mnemonic helpers ([`bip39`]).
//! * BIP-32 extended-key derivation ([`bip32::extended_key`]).
//! * NEP-2 encrypted-key encrypt/decrypt ([`nep2`]).
//! * Key pair management ([`key_pair`]) and address/script helpers ([`helper`]).
//! * Wallet accounts ([`account`]), the base wallet abstraction ([`wallet`]) and
//!   the concrete NEP-6 file-backed wallet ([`nep6`]).
//! * Transfer outputs ([`transfer_output`]) and the active-wallet provider
//!   ([`wallet_provider`]).
//! * Unified, policy-bound signing service contracts ([`signing`]).
//! * Accounts and account indexes for keys held by an HSM or enclave
//!   ([`external_key`]).
//!
//! # Features
//!
//! - `remote` (default): the outbound mTLS remote-signer transport in
//!   `signing::remote_client` (`MtlsRemoteSignerTransport`,
//!   `RemoteSignerProvider`) and its `reqwest`/TLS dependency. The
//!   remote-signing wire vocabulary in [`signing`] stays available without it.
//!
//! Disabling default features (`--no-default-features`) yields the wallet core
//! only — key management, accounts, NEP-2/NEP-6, and signing-service policy,
//! replay and provider contracts — with no TLS stack linked.

pub mod bip32;
pub mod bip39;

pub mod account;
pub mod external_key;
pub mod helper;
/// Hardware Security Module signing (Ledger / PKCS#11) (feature `hsm`).
#[cfg(feature = "hsm")]
pub mod hsm;
pub mod key_pair;
/// Page-locked, zeroize-on-drop secret byte buffer (`VirtualLock` / `mlock`).
pub mod memlock;
pub mod multisig;
pub mod nep2;
/// NEP-6 wallet container format and JSON types.
pub mod nep6;
/// Dedicated mTLS remote signer reference service (feature `signer-server`).
#[cfg(feature = "signer-server")]
#[forbid(unsafe_code)]
pub mod signer_server;
/// Unified external signer client, policy, and routing services.
pub mod signing;
/// Official Neo C# `v3.11.3` `SQLiteWallet` (`.db3`) format support.
#[cfg(feature = "sqlite")]
pub mod sqlite_wallet;
/// TEE sealing, attestation, wallet and fair-ordering support (feature `tee`).
#[cfg(feature = "tee")]
pub mod tee;
/// Token transfer destination output descriptor.
pub mod transfer_output;
/// Distributed ECDSA P-256 (`secp256r1`) threshold signing (MPC-TSS, feature `tss`).
#[cfg(feature = "tss")]
pub mod tss;
/// Wallet trait and standard wallet implementation.
pub mod wallet;
/// Thread-safe wallet provider abstraction for node services.
pub mod wallet_provider;

// BIP-39 mnemonic helpers re-exported at the crate root (used by integration tests).
pub use bip39::{get_mnemonic_code, get_mnemonic_code_with_language, mnemonic_to_entropy};

// Core wallet types re-exported at the crate root for ergonomic access.
pub use account::{Contract, StandardWalletAccount, UnlockState, WalletAccount, Witness};
pub use bip32::{ExtendedKey, KeyPath};
pub use external_key::{AccountIndex, ExternalKeyAccount, SigningBackend};
#[cfg(feature = "tx-builder")]
pub use helper::{AccountScriptResolver, emit_transfer};
pub use helper::{Base58CheckDecode, Helper, build_transfer_script, emit_transfer_bytes};
pub use key_pair::KeyPair;
pub use memlock::LockedSecret;
pub use multisig::{ContractSignatureContext, MultiSigWitnessBuilder, SignatureAddOutcome};
pub use nep2::ScryptParameters;
pub use nep6::{
    Nep6Account, Nep6AccountFile, Nep6ContractFile, Nep6ContractParameterFile, Nep6Wallet,
    Nep6WalletFactory, Nep6WalletFile,
};
#[cfg(feature = "sqlite")]
pub use sqlite_wallet::{SqliteWallet, SqliteWalletAccount, SqliteWalletFactory};
pub use transfer_output::TransferOutput;
pub use wallet::{Version, Wallet, WalletError, WalletFactory, WalletManager, WalletResult};
pub use wallet_provider::WalletProvider;

// Signing service types re-exported at the crate root.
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
