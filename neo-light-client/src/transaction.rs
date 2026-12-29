//! NEP-17 transfer transactions signed with a local key.
//!
//! The light client cannot execute a script, so the caller obtains the fees
//! from an RPC peer and [`Fees`] carries them into the transaction.

use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::payloads::{Signer, Transaction};
use neo_wallets::witness_from_signature;
use neo_wallets::{Helper, KeyPair, build_transfer_script};
use num_bigint::BigInt;

use crate::error::TransactionError;

/// The fees of a transaction, as returned by the RPC peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fees {
    /// Gas consumed by executing the script (`invokescript`).
    pub system_fee: i64,
    /// Gas for size and witness verification (`calculatenetworkfee`).
    pub network_fee: i64,
}

/// Builds an unsigned NEP-17 `transfer` of `amount` from `sender` to `recipient`.
///
/// `sender` is the only signer (`CalledByEntry`) and pays the fees.
///
/// # Errors
///
/// Returns [`TransactionError::Script`] when the amount cannot be pushed onto
/// the script stack.
pub fn build_transfer(
    asset: &UInt160,
    sender: &UInt160,
    recipient: &UInt160,
    amount: &BigInt,
    fees: Fees,
    valid_until_block: u32,
) -> Result<Transaction, TransactionError> {
    if fees.system_fee < 0
        || fees.network_fee < 0
        || fees.system_fee.checked_add(fees.network_fee).is_none()
    {
        return Err(TransactionError::InvalidFee);
    }
    let script = build_transfer_script(asset, sender, recipient, amount)?;

    let mut tx = Transaction::new();
    tx.set_script(script);
    tx.set_system_fee(fees.system_fee);
    tx.set_network_fee(fees.network_fee);
    tx.set_valid_until_block(valid_until_block);
    tx.set_signers(vec![Signer::new(*sender, WitnessScope::CALLED_BY_ENTRY)]);
    Ok(tx)
}

/// Signs the transaction with `key` and installs the signature witness.
///
/// # Errors
///
/// Returns [`TransactionError::Signing`] when the signing data cannot be derived
/// or the key fails to sign.
pub fn sign(tx: &mut Transaction, key: &KeyPair, network: u32) -> Result<(), TransactionError> {
    if tx.signers().len() != 1 {
        return Err(TransactionError::UnsupportedSignerCount(tx.signers().len()));
    }
    let signature = Helper::sign(tx, key, network).map_err(TransactionError::Signing)?;
    let witness = witness_from_signature(&signature, &key.get_verification_script())?;
    tx.set_witnesses(vec![witness]);
    Ok(())
}

/// Installs the witness of `key` with a 64-byte placeholder signature.
///
/// An RPC peer prices a transaction (`calculatenetworkfee`) only in its signed
/// form, with a witness per signer, and charges by the size the signature
/// takes, not by what it signs. Using a fixed syntactically valid low-S
/// `(r, s)` placeholder (`[0x01; 64]`, strictly in `1..n/2`) avoids signing an
/// empty message with the user's private key while keeping the signature
/// well-formed and preserving exact invocation script length. [`sign`] replaces
/// it with the real signature of the transaction.
///
/// # Errors
///
/// Returns [`TransactionError::Script`] when the witness script cannot be
/// built.
pub fn stamp(tx: &mut Transaction, key: &KeyPair) -> Result<(), TransactionError> {
    if tx.signers().len() != 1 {
        return Err(TransactionError::UnsupportedSignerCount(tx.signers().len()));
    }
    let placeholder = [0x01u8; 64];
    let witness = witness_from_signature(&placeholder, &key.get_verification_script())?;
    tx.set_witnesses(vec![witness]);
    Ok(())
}
