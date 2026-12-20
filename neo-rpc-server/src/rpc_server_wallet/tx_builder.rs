//! Snapshot-backed transaction construction, NEP-17 transfer assembly, and
//! network-fee pricing over `neo-wallets` + `neo-execution` + `neo-storage`.
//!
//! Moved out of `neo-wallets` so the wallet crate stays strictly free of
//! `neo-execution`, `neo-storage`, and `neo-vm` under every feature set.

mod network_fee;
#[cfg(test)]
mod tests;
mod transfer;

pub use network_fee::{
    AccountScriptResolver, calculate_network_fee, calculate_network_fee_with_wallet,
};
pub use transfer::{make_transaction, make_transfer_transaction};

use neo_primitives::UInt160;
use neo_wallets::{WalletError, emit_transfer_bytes};
use num_bigint::BigInt;

/// Appends a NEP-17 `transfer` invocation followed by `ASSERT` to `builder`.
pub fn emit_transfer(
    builder: &mut neo_vm::ScriptBuilder,
    asset_id: &UInt160,
    from: &UInt160,
    to: &UInt160,
    amount: &BigInt,
    data: Option<&dyn std::any::Any>,
) -> Result<(), WalletError> {
    let mut bytes = Vec::with_capacity(96);
    emit_transfer_bytes(&mut bytes, asset_id, from, to, amount, data)?;
    builder.emit_raw(&bytes);
    Ok(())
}
