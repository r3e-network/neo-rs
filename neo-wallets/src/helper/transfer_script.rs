//! Pure NEP-17 transfer script construction (no `neo-storage` or `ApplicationEngine`).

use crate::wallet::WalletError;
use neo_primitives::{CallFlags, UInt160};
use neo_vm::{OpCode, ScriptBuilder};
use num_bigint::BigInt;

/// Appends a NEP-17 `transfer` invocation followed by `ASSERT` to `builder`.
///
/// The argument order is the NeoVM stack order: `data`, `amount`, `to`,
/// `from`, then the packed argument array, the call flags, the method name and
/// the asset script hash. Exposed so callers that build a script without a
/// snapshot (the light client) emit the same script as
/// `Helper::make_transfer_transaction`.
///
/// # Errors
///
/// Returns [`WalletError::TransactionCreationFailed`] when the amount cannot be
/// pushed.
pub fn emit_transfer(
    builder: &mut ScriptBuilder,
    asset_id: &UInt160,
    from: &UInt160,
    to: &UInt160,
    amount: &BigInt,
    data: Option<&dyn std::any::Any>,
) -> Result<(), WalletError> {
    if let Some(extra) = data {
        if let Some(bytes) = extra.downcast_ref::<Vec<u8>>() {
            builder.emit_push(bytes);
        } else if let Some(text) = extra.downcast_ref::<String>() {
            builder.emit_push(text.as_bytes());
        } else {
            builder.emit_opcode(OpCode::PUSHNULL);
        }
    } else {
        builder.emit_opcode(OpCode::PUSHNULL);
    }

    builder
        .emit_push_bigint(amount.clone())
        .map_err(|e| WalletError::TransactionCreationFailed(e.to_string()))?;

    builder.emit_push(&to.to_bytes());
    builder.emit_push(&from.to_bytes());

    // Packed argument array: data, amount, to, from.
    builder.emit_push_int(4);
    builder.emit_opcode(OpCode::PACK);

    builder.emit_push_int(CallFlags::ALL.bits() as i64);
    builder.emit_push("transfer".as_bytes());
    builder.emit_push(&asset_id.to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .map_err(|e| WalletError::TransactionCreationFailed(e.to_string()))?;
    builder.emit_opcode(OpCode::ASSERT);
    Ok(())
}

/// Builds the complete NeoVM bytecode script for a single NEP-17 `transfer`
/// call without exposing `neo_vm::ScriptBuilder` to lightweight callers.
pub fn build_transfer_script(
    asset_id: &UInt160,
    from: &UInt160,
    to: &UInt160,
    amount: &BigInt,
) -> Result<Vec<u8>, WalletError> {
    let mut builder = ScriptBuilder::new();
    emit_transfer(&mut builder, asset_id, from, to, amount, None)?;
    Ok(builder.to_array())
}
