//! Shared wallet witness script helpers.
//!
//! Phase 3 S6b: sank from neo-node::wallet_scripts (shared by the HSM and
//! TEE wallet adapters).

use crate::{WalletError, WalletResult};
use neo_protocol::contract_scripts::OP_PUSHDATA1;
use neo_protocol::witness::Witness;

/// Builds the invocation script pushing a 64-byte signature (PUSHDATA1).
pub fn signature_invocation(signature: &[u8]) -> WalletResult<Vec<u8>> {
    if signature.len() != 64 {
        return Err(WalletError::SigningFailed(
            "Signature must be 64 bytes".to_string(),
        ));
    }

    let mut script = Vec::with_capacity(66);
    script.push(OP_PUSHDATA1);
    script.push(64);
    script.extend_from_slice(signature);
    Ok(script)
}

/// Builds a single-signature witness from a 64-byte signature and its verification script.
///
/// The standard account, the HSM adapter and the TEE adapter all assemble the
/// same witness, so the bytes are produced here next to [`signature_invocation`].
pub fn witness_from_signature(
    signature: &[u8],
    verification_script: &[u8],
) -> WalletResult<Witness> {
    Ok(Witness::new_with_scripts(
        signature_invocation(signature)?,
        verification_script.to_vec(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_vm::OpCode;

    #[test]
    fn signature_invocation_uses_neo_pushdata1_form() {
        let signature = [0xAB; 64];
        let invocation = signature_invocation(&signature).expect("invocation script");

        assert_eq!(invocation.len(), 66);
        assert_eq!(invocation[0], OpCode::PUSHDATA1.byte());
        assert_eq!(invocation[1], 0x40);
        assert_eq!(&invocation[2..], signature);
    }

    #[test]
    fn signature_invocation_rejects_non_64_byte_signature() {
        assert!(signature_invocation(&[0xAB; 63]).is_err());
        assert!(signature_invocation(&[0xAB; 65]).is_err());
    }
}
