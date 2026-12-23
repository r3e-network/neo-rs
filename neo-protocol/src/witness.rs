// Copyright (c) 2024 R3E Network
// Licensed under the MIT License. See LICENSE file for details.

//! Protocol witness scripts, script hash caching, and wire encoding.
//! Verification and VM execution belong to higher-layer adapters.

use neo_cryptography::Base64;
use neo_cryptography::Crypto;
use neo_cryptography::Hex;
use neo_primitives::UInt160;
use neo_primitives::codec::{Serializable, serializable::helper::get_var_size_bytes};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::OnceLock;

/// Protocol witness access without snapshot validation or VM execution.
pub trait WitnessData: neo_primitives::Verifiable {
    /// Gets the witnesses associated with this container.
    fn witnesses(&self) -> Vec<&Witness>;
    /// Gets mutable access to the witnesses associated with this container.
    fn witnesses_mut(&mut self) -> Vec<&mut Witness>;
}

// MultiSig 21/11 committee scripts fit within these existing wire limits.
/// Maximum allowed length of a witness invocation script in bytes (`Witness.MaxInvocationScript`).
pub const MAX_INVOCATION_SCRIPT: usize = 1024;
/// Maximum allowed length of a witness verification script in bytes (`Witness.MaxVerificationScript`).
pub const MAX_VERIFICATION_SCRIPT: usize = 1024;

/// Represents a witness of a verifiable object.
///
/// The scripts are private so that the cached [`Witness::script_hash`] cannot go
/// stale: mutating the verification script must always go through
/// [`Witness::set_verification_script`], which drops the cached hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Witness {
    /// Arguments for the verification script.
    invocation_script: Vec<u8>,
    /// Verification contract script, empty for deployed contracts.
    verification_script: Vec<u8>,
    #[serde(skip)]
    script_hash: OnceLock<UInt160>,
}

/// Equality compares only the scripts; the derived cache is not observable state.
impl PartialEq for Witness {
    fn eq(&self, other: &Self) -> bool {
        self.invocation_script == other.invocation_script
            && self.verification_script == other.verification_script
    }
}

impl Eq for Witness {}

impl Witness {
    /// Creates an empty witness.
    pub fn new() -> Self {
        Self {
            invocation_script: Vec::new(),
            verification_script: Vec::new(),
            script_hash: OnceLock::new(),
        }
    }

    /// Creates a witness with the specified scripts.
    pub fn new_with_scripts(invocation_script: Vec<u8>, verification_script: Vec<u8>) -> Self {
        Self {
            invocation_script,
            verification_script,
            script_hash: OnceLock::new(),
        }
    }

    /// Creates an empty witness.
    pub fn empty() -> Self {
        Self::new()
    }

    /// Consumes the witness and returns its `(invocation_script, verification_script)` buffers.
    pub fn into_scripts(self) -> (Vec<u8>, Vec<u8>) {
        (self.invocation_script, self.verification_script)
    }

    /// Returns the invocation script.
    pub fn invocation_script(&self) -> &[u8] {
        &self.invocation_script
    }
    /// Returns the verification script.
    pub fn verification_script(&self) -> &[u8] {
        &self.verification_script
    }

    /// Replaces the invocation script.
    ///
    /// The cached script hash covers only the verification script, so it stays valid.
    pub fn set_invocation_script(&mut self, script: Vec<u8>) {
        self.invocation_script = script;
    }

    /// Replaces the verification script and invalidates the cached script hash.
    pub fn set_verification_script(&mut self, script: Vec<u8>) {
        self.verification_script = script;
        self.script_hash = OnceLock::new();
    }

    /// Returns RIPEMD160(SHA256(verification_script)), cached until the script changes.
    pub fn script_hash(&self) -> UInt160 {
        *self
            .script_hash
            .get_or_init(|| UInt160::from(Crypto::hash160(&self.verification_script)))
    }

    /// Gets the serialized size.
    pub fn size(&self) -> usize {
        get_var_size_bytes(&self.invocation_script) + get_var_size_bytes(&self.verification_script)
    }

    /// Converts the witness to JSON with base64-encoded scripts.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "invocation": Base64::encode(&self.invocation_script),
            "verification": Base64::encode(&self.verification_script)
        })
    }

    /// Clones scripts and any already-computed hash.
    pub fn clone_witness(&self) -> Self {
        Self {
            invocation_script: self.invocation_script.clone(),
            verification_script: self.verification_script.clone(),
            script_hash: {
                let clone_cell = OnceLock::new();
                if let Some(hash) = self.script_hash.get() {
                    let _ = clone_cell.set(*hash);
                }
                clone_cell
            },
        }
    }
}

impl Default for Witness {
    fn default() -> Self {
        Self::new()
    }
}

impl Serializable for Witness {
    fn size(&self) -> usize {
        self.size()
    }
    fn serialize(
        &self,
        writer: &mut neo_primitives::codec::BinaryWriter,
    ) -> neo_primitives::codec::IoResult<()> {
        writer.write_var_bytes(&self.invocation_script)?;
        writer.write_var_bytes(&self.verification_script)?;
        Ok(())
    }
    fn deserialize(
        reader: &mut neo_primitives::codec::MemoryReader,
    ) -> neo_primitives::codec::IoResult<Self> {
        let invocation_script = reader.read_var_bytes(MAX_INVOCATION_SCRIPT)?;
        let verification_script = reader.read_var_bytes(MAX_VERIFICATION_SCRIPT)?;
        Ok(Self {
            invocation_script,
            verification_script,
            script_hash: OnceLock::new(),
        })
    }
}

impl fmt::Display for Witness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Witness {{ invocation: {}, verification: {} }}",
            Hex::encode(&self.invocation_script),
            Hex::encode(&self.verification_script)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_witness_new() {
        let witness = Witness::new();
        assert!(witness.invocation_script().is_empty());
        assert!(witness.verification_script().is_empty());
        assert!(witness.script_hash.get().is_none());
    }
    #[test]
    fn test_witness_empty() {
        let witness = Witness::empty();
        assert!(witness.invocation_script().is_empty());
        assert!(witness.verification_script().is_empty());
    }
    #[test]
    fn test_witness_new_with_scripts() {
        let witness = Witness::new_with_scripts(vec![1, 2, 3], vec![4, 5, 6]);
        assert_eq!(witness.invocation_script(), [1, 2, 3]);
        assert_eq!(witness.verification_script(), [4, 5, 6]);
    }
    #[test]
    fn test_witness_size() {
        assert_eq!(
            Witness::new_with_scripts(vec![1, 2, 3], vec![4, 5, 6]).size(),
            8
        );
    }
    #[test]
    fn witness_size_matches_serialized_length_at_var_size_boundaries() {
        for len in [0, 1, 252, 253, 254, 1024] {
            let witness = Witness::new_with_scripts(vec![0xAA; len], vec![0xBB; len]);
            let mut writer = neo_primitives::codec::BinaryWriter::new();
            Serializable::serialize(&witness, &mut writer).unwrap();
            assert_eq!(witness.size(), writer.as_bytes().len());
            assert_eq!(
                witness.size(),
                get_var_size_bytes(witness.invocation_script())
                    + get_var_size_bytes(witness.verification_script())
            );
        }
    }
    #[test]
    fn test_witness_clone() {
        let original = Witness::new_with_scripts(vec![1, 2, 3], vec![4, 5, 6]);
        let cloned = original.clone_witness();
        assert_eq!(original.invocation_script(), cloned.invocation_script());
        assert_eq!(original.verification_script(), cloned.verification_script());
    }
    #[test]
    fn test_witness_serialization() {
        let witness = Witness::new_with_scripts(vec![1, 2, 3], vec![4, 5, 6]);
        let mut writer = neo_primitives::codec::BinaryWriter::new();
        Serializable::serialize(&witness, &mut writer).unwrap();
        let bytes = writer.to_bytes();
        let mut reader = neo_primitives::codec::MemoryReader::new(&bytes);
        let decoded = <Witness as Serializable>::deserialize(&mut reader).unwrap();
        assert_eq!(witness.invocation_script(), decoded.invocation_script());
        assert_eq!(witness.verification_script(), decoded.verification_script());
    }
    #[test]
    fn set_verification_script_invalidates_cached_hash() {
        let mut witness = Witness::new_with_scripts(vec![], vec![1]);
        let original_hash = witness.script_hash();
        assert_eq!(original_hash, UInt160::from(Crypto::hash160(&[1])));
        witness.set_verification_script(vec![2]);
        assert_eq!(witness.verification_script(), [2]);
        assert_eq!(witness.script_hash(), UInt160::from(Crypto::hash160(&[2])));
        assert_ne!(witness.script_hash(), original_hash);
        assert_eq!(witness.clone_witness().script_hash(), witness.script_hash());
    }
    #[test]
    fn set_invocation_script_keeps_the_verification_script_hash() {
        let mut witness = Witness::new_with_scripts(vec![1], vec![2]);
        let hash = witness.script_hash();
        witness.set_invocation_script(vec![3, 4]);
        assert_eq!(witness.invocation_script(), [3, 4]);
        assert_eq!(witness.script_hash(), hash);
    }
    #[test]
    fn equality_ignores_the_cached_hash() {
        let cold = Witness::new_with_scripts(vec![1], vec![2]);
        let warm = Witness::new_with_scripts(vec![1], vec![2]);
        let _ = warm.script_hash();
        assert_eq!(cold, warm);
        let mut changed = warm.clone();
        changed.set_verification_script(vec![3]);
        assert_ne!(cold, changed);
    }
}
