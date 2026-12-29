//! Errors of the light client.

use thiserror::Error;

/// A header failed chain verification.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ChainError {
    /// The header does not directly follow the tip.
    #[error("header index {actual} does not follow tip index {tip}")]
    NonConsecutiveIndex {
        /// Current tip block index.
        tip: u32,
        /// Rejected header index.
        actual: u32,
    },
    /// The header's `prev_hash` is not the hash of the tip.
    #[error("previous hash mismatch")]
    PreviousHashMismatch,
    /// The header's timestamp is not strictly after the tip's.
    #[error("timestamp {actual} is not after the tip timestamp {tip}")]
    NonIncreasingTimestamp {
        /// Current tip block timestamp in milliseconds.
        tip: u64,
        /// Rejected header timestamp in milliseconds.
        actual: u64,
    },
    /// The primary index is outside the validator count.
    #[error("primary index {actual} is not below the validator count {validators}")]
    InvalidPrimaryIndex {
        /// Primary validator index from the header.
        actual: u8,
        /// Expected validator committee size.
        validators: i32,
    },
    /// The header carries an unsupported version number (`> 1`).
    #[error("unsupported header version {actual}")]
    UnsupportedVersion {
        /// Rejected header version.
        actual: u32,
    },
    /// The header version moved backward (e.g. version 1 back to version 0).
    #[error("header version {actual} is below tip version {tip}")]
    VersionDowngrade {
        /// Current tip header version.
        tip: u32,
        /// Rejected header version.
        actual: u32,
    },
    /// The witness is not for the account that has to sign: the `next_consensus`
    /// account of a header's predecessor, or the state validators for a state root.
    #[error("witness does not belong to the signing account")]
    UnexpectedWitnessAccount,
    /// The witness is not a standard signature or multisig witness, so there is
    /// nothing to verify without the VM.
    #[error("witness is not a standard signature or multisig witness")]
    UnsupportedWitness,
    /// The witness signatures do not verify.
    #[error("witness signature verification failed")]
    InvalidSignature,
    /// Bytes follow the serialized header.
    #[error("header carries trailing bytes")]
    TrailingBytes,
    /// The state root belongs to a block below the anchor or above the tip.
    #[error("state root index {actual} is outside the verified range {lowest}..={highest}")]
    StateRootOutsideChain {
        /// Lowest verified anchor height.
        lowest: u32,
        /// Highest verified tip height.
        highest: u32,
        /// Rejected state root index.
        actual: u32,
    },
    /// The state root is not signed yet, so there is nothing to verify.
    #[error("state root carries no validator witness")]
    MissingStateRootWitness,
    /// The state validators are not named, so no state root can be verified.
    #[error("the state validators are not set")]
    MissingStateValidators,
    /// A header could not be (de)serialized or hashed.
    #[error(transparent)]
    Io(#[from] neo_primitives::codec::IoError),
    /// The signing data of a header could not be derived.
    #[error(transparent)]
    Primitive(#[from] neo_primitives::PrimitiveError),
    /// A cryptographic primitive rejected the witness.
    #[error("{0}")]
    Crypto(String),
}

/// A state proof was rejected.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StateError {
    /// The proof proves a different storage key than the one requested.
    #[error("proof proves key {proven:x?}, not the requested key")]
    KeyMismatch {
        /// Storage key encoded in the state proof.
        proven: Vec<u8>,
    },
    /// The trie rejected the proof or the stored value is not an account.
    #[error(transparent)]
    Trie(#[from] neo_mpt::MptError),
    /// The proven value is not a fungible token account.
    #[error("{0}")]
    Account(String),
}

/// A transaction could not be built or signed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum TransactionError {
    /// The transfer script could not be emitted.
    #[error(transparent)]
    Script(#[from] neo_wallets::WalletError),
    /// The transaction could not be signed.
    #[error("{0}")]
    Signing(String),
    /// A transaction fee supplied by an untrusted source was negative or overflowed `i64`.
    #[error("transaction fees must be non-negative and must not overflow")]
    InvalidFee,
    /// `sign` / `stamp` received a transaction whose signer count is not exactly one.
    #[error("expected exactly one signer, got {0}")]
    UnsupportedSignerCount(usize),
}
