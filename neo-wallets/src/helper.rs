//! Wallet helper utilities.
//!
//! Conversions between script hashes, Neo addresses and verification scripts,
//! plus the transaction / network-fee construction helpers. Mirrors the C#
//! `Neo.Wallets.Helper` class as ported into `neo-core`'s `wallets::helper`.
//!
//! The fee/transaction builders were migrated from `neo-core` on top of the
//! decomposed crates (`neo-protocol`, `neo-smart-contract`,
//! `neo-native-contracts`, `neo-storage`, `neo-vm`, `neo-codec`) so `neo-wallets`
//! keeps a full `Helper` surface without depending on the `neo-core` monolith.

mod base58;
#[cfg(feature = "tx-builder")]
mod network_fee;
#[cfg(all(test, feature = "tx-builder"))]
mod tests;
#[cfg(feature = "tx-builder")]
mod transfer;
mod transfer_script;

pub use base58::Base58CheckDecode;
#[cfg(feature = "tx-builder")]
pub use network_fee::AccountScriptResolver;
#[cfg(feature = "tx-builder")]
pub use transfer_script::emit_transfer;
pub use transfer_script::{build_transfer_script, emit_transfer_bytes};

use crate::key_pair::KeyPair;
use base58::map_address_error;
use neo_protocol::contract_scripts as ContractHelper;
use neo_primitives::{UInt160, Verifiable};
use neo_protocol::get_sign_data_vec;

/// A helper class related to wallets.
///
/// Matches the C# `Neo.Wallets.Helper` class.
#[derive(Debug, Clone, Copy)]
pub struct Helper;

impl Helper {
    /// Signs a verifiable payload with the specified private key (C# `Sign`).
    ///
    /// # Errors
    ///
    /// Returns a human readable error when the signing preimage cannot be
    /// derived or the key fails to sign.
    pub fn sign(
        verifiable: &dyn Verifiable,
        key: &KeyPair,
        network: u32,
    ) -> Result<Vec<u8>, String> {
        let sign_data = get_sign_data_vec(verifiable, network).map_err(|e| e.to_string())?;
        key.sign(&sign_data).map_err(|e| e.to_string())
    }

    /// Converts the specified script hash to a Neo address (C# `ToAddress`).
    #[must_use]
    pub fn to_address(script_hash: &UInt160, version: u8) -> String {
        script_hash.to_address_with_version(version)
    }

    /// Converts the specified Neo address to a script hash (C# `ToScriptHash`).
    ///
    /// # Errors
    ///
    /// Returns a human readable error when the address is not valid Base58Check,
    /// has an unexpected length, or carries a different address version.
    pub fn to_script_hash(address: &str, version: u8) -> Result<UInt160, String> {
        UInt160::from_address_with_version(address, version).map_err(map_address_error)
    }

    /// Creates a signature redeem (verification) script for a public key.
    ///
    /// Layout: `PUSHDATA1 <len> <pubkey> SYSCALL <checkSigHash>` (40 bytes for a
    /// 33-byte compressed public key). Matches C# `Contract.CreateSignatureRedeemScript`.
    ///
    /// The layout is owned by `neo-smart-contract`; this stays a thin
    /// wallet-facing delegate so the two crates cannot drift apart.
    #[must_use]
    pub fn signature_redeem_script(public_key: &[u8]) -> Vec<u8> {
        ContractHelper::signature_redeem_script(public_key)
    }

    /// Returns the 4-byte interop hash of `System.Crypto.CheckSig`.
    ///
    /// Delegates to `neo-smart-contract`, which derives it from
    /// `neo_vm::interop_hash`, the single source of the interop hash.
    #[must_use]
    pub fn check_sig_hash() -> [u8; 4] {
        ContractHelper::check_sig_hash()
    }

    /// XOR operation on two equal-length byte arrays (C# `XOR`).
    ///
    /// # Errors
    ///
    /// Returns an error when the two slices differ in length.
    pub fn xor(x: &[u8], y: &[u8]) -> Result<Vec<u8>, String> {
        if x.len() != y.len() {
            return Err(format!(
                "The x.Length({}) and y.Length({}) must be equal.",
                x.len(),
                y.len()
            ));
        }
        let mut result = vec![0u8; x.len()];
        for (i, result_byte) in result.iter_mut().enumerate() {
            *result_byte = x[i] ^ y[i];
        }
        Ok(result)
    }
}
