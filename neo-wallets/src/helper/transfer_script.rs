//! Pure NEP-17 transfer script construction (no `neo-storage`, `neo-execution`, or `neo-vm`).

use crate::wallet::WalletError;
use neo_cryptography::Crypto;
use neo_primitives::{CallFlags, UInt160};
use neo_protocol::contract_scripts::{
    OP_PUSH0, OP_PUSHDATA1, OP_PUSHINT8, OP_PUSHINT16, OP_PUSHINT32, OP_PUSHINT64, OP_PUSHM1,
    OP_SYSCALL, feed_push_int,
};
use num_bigint::{BigInt, Sign};
use std::sync::OnceLock;

const OP_PUSHINT128: u8 = 0x04;
const OP_PUSHINT256: u8 = 0x05;
const OP_PUSHNULL: u8 = 0x0B;
const OP_PUSHDATA2: u8 = 0x0D;
const OP_PUSHDATA4: u8 = 0x0E;
const OP_ASSERT: u8 = 0x39;
const OP_PACK: u8 = 0xC0;

#[inline]
fn system_contract_call_hash() -> [u8; 4] {
    static HASH: OnceLock<[u8; 4]> = OnceLock::new();
    *HASH.get_or_init(|| {
        let digest = Crypto::sha256(b"System.Contract.Call");
        [digest[0], digest[1], digest[2], digest[3]]
    })
}

#[inline]
fn emit_push_bytes(out: &mut Vec<u8>, data: &[u8]) {
    let len = data.len();
    if len <= 0xFF {
        out.reserve(2 + len);
        out.push(OP_PUSHDATA1);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.reserve(3 + len);
        out.push(OP_PUSHDATA2);
        out.extend_from_slice(&(len as u16).to_le_bytes());
    } else {
        out.reserve(5 + len);
        out.push(OP_PUSHDATA4);
        out.extend_from_slice(&(len as u32).to_le_bytes());
    }
    out.extend_from_slice(data);
}

fn emit_push_bigint(out: &mut Vec<u8>, value: &BigInt) -> Result<(), WalletError> {
    if let Ok(v) = i64::try_from(value)
        && (-1..=16).contains(&v)
    {
        if v == -1 {
            out.push(OP_PUSHM1);
        } else {
            out.push(OP_PUSH0.wrapping_add(v as u8));
        }
        return Ok(());
    }

    let mut bytes = value.to_signed_bytes_le();
    if bytes.is_empty() {
        bytes.push(0);
    }
    let (opcode, target_len) = match bytes.len() {
        0..=1 => (OP_PUSHINT8, 1),
        2 => (OP_PUSHINT16, 2),
        3..=4 => (OP_PUSHINT32, 4),
        5..=8 => (OP_PUSHINT64, 8),
        9..=16 => (OP_PUSHINT128, 16),
        17..=32 => (OP_PUSHINT256, 32),
        _ => {
            return Err(WalletError::TransactionCreationFailed(
                "BigInteger value exceeds PUSHINT256 capacity".to_string(),
            ));
        }
    };
    let fill = if matches!(value.sign(), Sign::Minus) {
        0xFF
    } else {
        0x00
    };
    out.reserve(1 + target_len);
    out.push(opcode);
    out.extend_from_slice(&bytes);
    out.resize(out.len() + (target_len - bytes.len()), fill);
    Ok(())
}

/// Appends a NEP-17 `transfer` invocation followed by `ASSERT` directly to `out`.
///
/// Matches `neo_vm::ScriptBuilder` byte-for-byte without depending on `neo-vm`.
///
/// # Errors
///
/// Returns [`WalletError::TransactionCreationFailed`] when `amount` exceeds `PUSHINT256`.
pub fn emit_transfer_bytes(
    out: &mut Vec<u8>,
    asset_id: &UInt160,
    from: &UInt160,
    to: &UInt160,
    amount: &BigInt,
    data: Option<&dyn std::any::Any>,
) -> Result<(), WalletError> {
    if let Some(extra) = data {
        if let Some(bytes) = extra.downcast_ref::<Vec<u8>>() {
            emit_push_bytes(out, bytes);
        } else if let Some(text) = extra.downcast_ref::<String>() {
            emit_push_bytes(out, text.as_bytes());
        } else {
            out.push(OP_PUSHNULL);
        }
    } else {
        out.push(OP_PUSHNULL);
    }

    emit_push_bigint(out, amount)?;
    emit_push_bytes(out, to.as_byte_slice());
    emit_push_bytes(out, from.as_byte_slice());

    // Packed argument array: data, amount, to, from.
    feed_push_int(4, |bytes| out.extend_from_slice(bytes));
    out.push(OP_PACK);

    feed_push_int(CallFlags::ALL.bits() as i64, |bytes| {
        out.extend_from_slice(bytes)
    });
    emit_push_bytes(out, b"transfer");
    emit_push_bytes(out, asset_id.as_byte_slice());
    out.push(OP_SYSCALL);
    out.extend_from_slice(&system_contract_call_hash());
    out.push(OP_ASSERT);
    Ok(())
}

/// Appends a NEP-17 `transfer` invocation followed by `ASSERT` to `builder`.
#[cfg(feature = "tx-builder")]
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

/// Builds the complete NeoVM bytecode script for a single NEP-17 `transfer`
/// call without depending on `neo-vm`.
pub fn build_transfer_script(
    asset_id: &UInt160,
    from: &UInt160,
    to: &UInt160,
    amount: &BigInt,
) -> Result<Vec<u8>, WalletError> {
    let mut script = Vec::with_capacity(96);
    emit_transfer_bytes(&mut script, asset_id, from, to, amount, None)?;
    Ok(script)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_vm::{OpCode, ScriptBuilder};

    #[test]
    fn pure_transfer_script_matches_script_builder_byte_for_byte() {
        let asset = UInt160::from([0x11; 20]);
        let from = UInt160::from([0x22; 20]);
        let to = UInt160::from([0x33; 20]);
        let amounts = [
            BigInt::from(-1),
            BigInt::from(0),
            BigInt::from(1),
            BigInt::from(16),
            BigInt::from(17),
            BigInt::from(127),
            BigInt::from(128),
            BigInt::from(-128),
            BigInt::from(-129),
            BigInt::from(i64::MAX),
            BigInt::from(i64::MIN),
            BigInt::from(i128::MAX),
            BigInt::from(1u8) << 200,
        ];
        for amount in amounts {
            let pure = build_transfer_script(&asset, &from, &to, &amount).expect("pure script");

            let mut builder = ScriptBuilder::new();
            builder.emit_opcode(OpCode::PUSHNULL);
            builder.emit_push_bigint(amount.clone()).expect("bigint");
            builder.emit_push(to.as_byte_slice());
            builder.emit_push(from.as_byte_slice());
            builder.emit_push_int(4);
            builder.emit_opcode(OpCode::PACK);
            builder.emit_push_int(CallFlags::ALL.bits() as i64);
            builder.emit_push(b"transfer");
            builder.emit_push(asset.as_byte_slice());
            builder.emit_syscall("System.Contract.Call").expect("syscall");
            builder.emit_opcode(OpCode::ASSERT);
            assert_eq!(pure, builder.to_array(), "mismatch for amount={amount}");
        }
    }
}
