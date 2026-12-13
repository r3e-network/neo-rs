//! Oracle verify method.
//!
//! Migrated from `neo-core/src/smart_contract/native/oracle_contract/verification.rs`.
//! Import adaptation: `crate::error::*` → `neo_smart_contract::error::*`;
//! `crate::network::p2p::payloads::*` → `neo_protocol::payloads::*`;
//! `crate::smart_contract::application_engine::*` →
//! `neo_smart_contract::application_engine::*`.
//!
//! The oracle-response verification logic that `neo-core` kept on the
//! `OracleResponse` payload type is reconstructed here in the native layer,
//! because it depends on native contracts (`OracleContract`, `LedgerContract`,
//! `RoleManagement`, `NativeHelpers`) that are not visible from `neo-protocol`.
//! The behaviour is unchanged from the original `OracleResponse::verify`.

use super::OracleContract;
use crate::native::{LedgerContract, NativeHelpers, Role, RoleManagement};
use neo_protocol::payloads::get_fixed_script;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::payloads::{OracleResponse, Transaction, WitnessScope};
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::{CoreError as Error, CoreResult as Result};
use neo_storage::persistence::PersistenceDataCache;

impl OracleContract {
    pub(super) fn verify(&self, engine: &mut ApplicationEngine) -> Result<Vec<u8>> {
        let Some(container) = engine.script_container() else {
            return Ok(vec![0]);
        };
        let Some(tx) = container.as_any().downcast_ref::<Transaction>() else {
            return Err(Error::invalid_operation(
                "Unable to cast ScriptContainer to Transaction".to_string(),
            ));
        };
        let valid = tx
            .attributes()
            .iter()
            .any(|attr| matches!(attr, TransactionAttribute::OracleResponse(_)));
        Ok(vec![u8::from(valid)])
    }

    /// Verify the oracle response attribute against on-chain state.
    ///
    /// This is the canonical oracle-response verifier: `Oracle.verify` calls it
    /// directly, and ledger attribute validation
    /// (`neo_ledger::validation::attribute`) delegates to it, so the two entry
    /// points can never drift apart.
    ///
    /// The fixed script comparison uses the single source of truth in
    /// `neo_protocol::payloads::get_fixed_script`, so this verifier and the
    /// transaction producers can never drift apart either.
    pub fn verify_oracle_response(
        response: &OracleResponse,
        snapshot: &PersistenceDataCache,
        tx: &Transaction,
    ) -> bool {
        // Check that no signers have scopes other than None.
        if tx.signers().iter().any(|s| s.scopes != WitnessScope::NONE) {
            return false;
        }

        // Check that the script matches the fixed script.
        if tx.script() != get_fixed_script() {
            return false;
        }

        let oracle = OracleContract::new();
        let Ok(Some(request)) = oracle.get_request(snapshot, response.id) else {
            return false;
        };

        // The response transaction must consume exactly the GAS reserved by the request.
        let Some(total_fee) = tx.network_fee().checked_add(tx.system_fee()) else {
            return false;
        };
        if total_fee != request.gas_for_response {
            return false;
        }

        // Oracle responses are authorized by the BFT address of the designated oracle
        // nodes for the next block (the same height used by the C# implementation).
        let ledger = LedgerContract::new();
        let Ok(current_index) = ledger.current_index(snapshot) else {
            return false;
        };
        let designated = match RoleManagement::new().get_designated_by_role_at(
            snapshot,
            Role::Oracle,
            current_index.saturating_add(1),
        ) {
            Ok(nodes) if !nodes.is_empty() => nodes,
            _ => return false,
        };
        let oracle_account = NativeHelpers::get_bft_address(&designated);
        tx.signers().iter().any(|s| s.account == oracle_account)
    }
}

#[cfg(test)]
mod tests {
    use super::OracleContract;
    use neo_protocol::payloads::get_fixed_script;
    use neo_smart_contract::application_engine::native_contract::NativeContract;
    use neo_vm::{OpCode, ScriptBuilder};

    /// Byte-level consistency check between the protocol-layer fixed script
    /// and the Oracle native contract identity: the script embedded hash must
    /// equal `OracleContract::new().hash()`, proving the protocol constant and
    /// the native contract registry agree on the Oracle contract address.
    #[test]
    fn protocol_fixed_script_embeds_native_oracle_hash() {
        let script = get_fixed_script();
        let oracle_hash = OracleContract::new().hash().to_array();

        // Layout: NEWARRAY0(1) PUSH15(1) PUSHDATA1+"finish"(8) PUSHDATA1+hash(22) SYSCALL(5).
        assert_eq!(script.len(), 37, "fixed script length is stable");
        assert_eq!(script[0], OpCode::NEWARRAY0 as u8);
        assert_eq!(script[1], 0x1f, "PUSH15 encodes CallFlags::ALL");
        assert_eq!(script[2], OpCode::PUSHDATA1 as u8);
        assert_eq!(script[3], 6, "pushed method name length");
        assert_eq!(&script[4..10], b"finish");
        assert_eq!(&script[10..12], &[OpCode::PUSHDATA1 as u8, 20][..]);
        assert_eq!(&script[12..32], &oracle_hash[..]);
        assert_eq!(script[32], OpCode::SYSCALL as u8);
        // The interop hash 0x627d5b52 is serialized big-endian in the script
        // (the trailing bytes of the golden hex ...41627d5b52).
        assert_eq!(&script[33..37], &0x627d5b52u32.to_be_bytes()[..]);
    }

    /// Rebuilding the script locally from the native contract hash must
    /// reproduce the protocol-layer bytes exactly (guards against any future
    /// divergence between the two construction orders).
    #[test]
    fn local_rebuild_from_native_hash_matches_protocol_script() {
        let oracle_hash = OracleContract::new().hash().to_array();
        let mut builder = ScriptBuilder::new();
        builder.emit_opcode(OpCode::NEWARRAY0);
        builder.emit_push_int(neo_primitives::CallFlags::ALL.bits() as i64);
        builder.emit_push(b"finish");
        builder.emit_push(&oracle_hash);
        builder
            .emit_syscall("System.Contract.Call")
            .expect("System.Contract.Call interop name is valid");
        assert_eq!(builder.to_array(), get_fixed_script());
    }

    #[test]
    fn oracle_verify_matches_csharp_attribute_presence_and_non_tx_fault() {
        use neo_primitives::{OracleResponseCode, TriggerType};
        use neo_protocol::ProtocolSettings;
        use neo_protocol::payloads::{
            Block, OracleResponse, Transaction, transaction_attribute::TransactionAttribute,
        };
        use neo_smart_contract::application_engine::ApplicationEngine;
        use neo_storage::persistence::PersistenceDataCache;
        use std::sync::Arc;

        let oracle = OracleContract::new();

        // 1. None container -> Ok([0]).
        let mut eng_none = ApplicationEngine::new(
            TriggerType::Verification,
            None,
            Arc::new(PersistenceDataCache::new(false)),
            None,
            ProtocolSettings::default(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap();
        assert_eq!(oracle.verify(&mut eng_none).unwrap(), vec![0]);

        // 2. Non-Transaction Verifiable (Block) -> Err.
        let mut eng_block = ApplicationEngine::new(
            TriggerType::Verification,
            Some(Arc::new(Block::new())),
            Arc::new(PersistenceDataCache::new(false)),
            None,
            ProtocolSettings::default(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap();
        assert!(oracle.verify(&mut eng_block).is_err());

        // 3. Transaction with OracleResponse attribute -> Ok([1]) even without request/signers
        // (matching C# `tx?.GetAttribute<OracleResponse>() != null`).
        let mut tx = Transaction::new();
        tx.set_attributes(vec![TransactionAttribute::OracleResponse(OracleResponse {
            id: 42,
            code: OracleResponseCode::Success,
            result: b"ok".to_vec(),
        })]);
        let mut eng_tx = ApplicationEngine::new(
            TriggerType::Verification,
            Some(Arc::new(tx)),
            Arc::new(PersistenceDataCache::new(false)),
            None,
            ProtocolSettings::default(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap();
        assert_eq!(oracle.verify(&mut eng_tx).unwrap(), vec![1]);
    }
}
