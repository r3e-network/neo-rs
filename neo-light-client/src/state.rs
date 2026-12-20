//! State proof verification against a state root.
//!
//! Proofs use the StateService wire format (`getproof`), which
//! [`StateProof::decode`] owns. The state root comes from the RPC peer too, but
//! is accepted only after `HeaderChain::verify_state_root` has checked its
//! validator signature (see the crate trust model).

use neo_cryptography::Crypto;
use neo_mpt::StateProof;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::contract_scripts::{PREFIX_ACCOUNT, decode_account_balance};
use neo_protocol::payloads::Witness;
use num_bigint::BigInt;

use crate::error::StateError;

/// A state root as an RPC peer serves it (`getstateroot`): the block it belongs
/// to, the root hash and the validator signature, laid out like the record the
/// state service stores.
#[derive(Debug, Clone)]
pub struct StateRoot {
    /// Version of the state root format.
    pub version: u8,
    /// Block the state root belongs to.
    pub index: u32,
    /// Root hash of the state trie after that block.
    pub root_hash: UInt256,
    /// Validator signature; absent until the validators have signed the root.
    pub witness: Option<Witness>,
}

impl StateRoot {
    /// Creates a state root.
    pub fn new(version: u8, index: u32, root_hash: UInt256, witness: Option<Witness>) -> Self {
        Self {
            version,
            index,
            root_hash,
            witness,
        }
    }

    /// The hash of the signed payload `version ++ index ++ root_hash`.
    ///
    /// A single SHA-256, where a block is hashed twice; the state validators
    /// sign `network ++ hash`.
    #[must_use]
    pub fn hash(&self) -> UInt256 {
        let mut payload = Vec::with_capacity(37);
        payload.push(self.version);
        payload.extend_from_slice(&self.index.to_le_bytes());
        payload.extend(self.root_hash.as_bytes());
        UInt256::from(Crypto::sha256(&payload))
    }
}

/// Verifies a state proof against `root` and returns the proven value.
///
/// # Errors
///
/// Returns [`StateError::Trie`] when the proof is malformed or its nodes do not
/// hash-link to `root`.
pub fn verify_proof(root: &UInt256, proof: &[u8]) -> Result<Vec<u8>, StateError> {
    Ok(StateProof::decode(proof)?.verify(*root)?)
}

/// Verifies a proof for the storage `key` of `contract` against `root`.
///
/// `contract` is the contract prefix of the storage key: the little-endian id
/// of a native contract, or the script hash of a deployed contract.
///
/// # Errors
///
/// Returns [`StateError::KeyMismatch`] when the proof is for another key, so a
/// peer cannot answer a request with a valid proof of unrelated data.
pub fn verify_storage_proof(
    root: &UInt256,
    proof: &[u8],
    contract: &[u8],
    key: &[u8],
) -> Result<Vec<u8>, StateError> {
    let proof = StateProof::decode(proof)?;
    let mut expected = contract.to_vec();
    expected.extend_from_slice(key);
    if proof.key != expected {
        return Err(StateError::KeyMismatch { proven: proof.key });
    }
    Ok(proof.verify(*root)?)
}

/// The storage key suffix of a NEP-17 account balance: `0x14 ++ account`.
#[must_use]
pub fn nep17_balance_key(account: &UInt160) -> Vec<u8> {
    let mut key = vec![PREFIX_ACCOUNT];
    key.extend_from_slice(&account.as_bytes());
    key
}

/// Reads the balance out of a proven NEP-17 account value.
///
/// # Errors
///
/// Returns [`StateError::Account`] when the value is not a token account.
pub fn decode_balance(value: &[u8]) -> Result<BigInt, StateError> {
    decode_account_balance(value).map_err(StateError::Account)
}
