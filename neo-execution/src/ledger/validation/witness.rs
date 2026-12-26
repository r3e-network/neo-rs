use super::resolver::{LedgerWitnessHashResolver, VerifiableExt};
use crate::application_engine::{ApplicationEngine, EngineNativeServices, WitnessHashResolver};
use crate::composition::standard_native_services;
use crate::error::{CoreError, CoreResult};
use crate::helper::Helper;
use neo_primitives::{
    CallFlags, ContractBasicMethod, ContractParameterType, TriggerType, UInt160, UInt256,
    Verifiable,
};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::{Witness, WitnessData};
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::VmState;
use std::any::Any;
use std::sync::{Arc, OnceLock};

/// Shared ledger-validation native services reusing a single process-wide
/// `LedgerWitnessHashResolver` allocation.
pub(super) fn ledger_native_services() -> EngineNativeServices {
    static RESOLVER: OnceLock<Arc<dyn WitnessHashResolver>> = OnceLock::new();
    standard_native_services(Arc::clone(
        RESOLVER.get_or_init(|| Arc::new(LedgerWitnessHashResolver)),
    ))
}

/// Verifies all witnesses on `verifiable` within the given `max_gas` budget.
pub fn verify_witnesses<V: VerifiableExt>(
    verifiable: &V,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    max_gas: i64,
    cap_gas: bool,
) -> bool {
    if max_gas < 0 {
        return false;
    }
    // v3.11.2 `Helper.VerifyWitnesses`: the gas cap is optional so block
    // headers can verify against the caller-provided budget verbatim
    // (`Header.Verify` passes `capGas: false`).
    let max_gas = if cap_gas {
        max_gas.min(Helper::MAX_VERIFICATION_GAS)
    } else {
        max_gas
    };
    // Neo v3.11.6 (`Helper.VerifyWitnesses`, PR #4874): a version-1 header can
    // omit its verification script and inherit it from an earlier block.
    let v1_header = verifiable
        .as_any()
        .downcast_ref::<neo_protocol::payloads::Block>()
        .map(|b| &b.header)
        .or_else(|| {
            verifiable
                .as_any()
                .downcast_ref::<neo_protocol::payloads::Header>()
        });
    if let Some(header) = v1_header
        && header.version() == 1
    {
        return super::header::verify_header_witness_v1(header, settings, snapshot, None, max_gas);
    }
    let hashes = verifiable.script_hashes_for_verifying(snapshot);
    let witnesses = WitnessData::witnesses(verifiable);
    if hashes.len() != witnesses.len() {
        return false;
    }
    let mut remaining_gas = max_gas;
    for (i, hash) in hashes.iter().enumerate() {
        match verify_witness(
            verifiable,
            settings,
            snapshot,
            hash,
            witnesses[i],
            remaining_gas,
        ) {
            Ok(fee) => remaining_gas -= fee,
            Err(_) => return false,
        }
    }
    true
}

/// Verifies a single `witness` for `hash` on `verifiable` and returns the GAS consumed.
pub fn verify_witness<V: VerifiableExt>(
    verifiable: &V,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    hash: &UInt160,
    witness: &Witness,
    max_gas: i64,
) -> CoreResult<i64> {
    let cloned_snapshot = Arc::new(snapshot.clone_cache());
    let container_hash = verifiable
        .hash()
        .map_err(|error| CoreError::invalid_operation(error.to_string()))?;
    let container: Arc<dyn Verifiable> = if let Some(transaction) = verifiable.as_transaction() {
        Arc::new(transaction.clone())
    } else {
        Arc::new(VerifiableHashContainer {
            hash: container_hash,
            hash_data: verifiable.hash_data(),
            script_hashes: verifiable.script_hashes_for_verifying(snapshot),
        })
    };
    let mut engine = ApplicationEngine::new(
        TriggerType::Verification,
        Some(container),
        cloned_snapshot,
        None,
        settings.clone(),
        max_gas,
        None,
        ledger_native_services(),
    )?;
    neo_vm::validate_strict_script(witness.invocation_script())
        .map_err(|err| CoreError::invalid_operation(err.clone()))?;
    if witness.verification_script().is_empty() {
        load_contract_verification(&mut engine, snapshot, hash)?;
    } else {
        if engine.is_native_contract_hash(hash) {
            return Err(CoreError::invalid_operation(
                "Cannot verify native contract".to_string(),
            ));
        }
        if *hash != witness.script_hash() {
            return Err(CoreError::invalid_operation(
                "Witness script hash mismatch".to_string(),
            ));
        }
        neo_vm::validate_strict_script(witness.verification_script())
            .map_err(|err| CoreError::invalid_operation(err.clone()))?;
        engine.load_script(
            witness.verification_script().to_vec(),
            CallFlags::READ_ONLY,
            Some(*hash),
        )?;
    }
    engine.load_script(witness.invocation_script().to_vec(), CallFlags::NONE, None)?;
    engine.execute()?;
    if engine.state() == VmState::FAULT {
        return Err(CoreError::invalid_operation(
            "Verification execution faulted".to_string(),
        ));
    }
    let result_stack = engine.result_stack();
    if result_stack.len() != 1 {
        return Err(CoreError::invalid_operation(format!(
            "Verification must leave exactly 1 item on stack, got {}",
            result_stack.len(),
        )));
    }
    let result = result_stack
        .peek(0)
        .map_err(|error| CoreError::invalid_operation(format!("Failed to peek result: {error}")))?;
    if !result.as_bool().unwrap_or(false) {
        return Err(CoreError::invalid_operation(
            "Verification returned false".to_string(),
        ));
    }
    Ok(engine.fee_consumed())
}

/// Loads the contract `verify` target for the empty-verification-script
/// witness path into the engine.
///
/// One owner for the resolution chain (deployed contract, parameterless
/// `verify` method, `Boolean` return) shared by the ledger verifiers; the
/// error texts are the C# `VerifyWitnesses` ones.
pub(super) fn load_contract_verification(
    engine: &mut ApplicationEngine,
    snapshot: &PersistenceDataCache,
    hash: &UInt160,
) -> CoreResult<()> {
    let Some(contract) = engine.resolve_deployed_contract_cached(snapshot, hash)? else {
        return Err(CoreError::invalid_operation(format!(
            "Contract not found for hash {hash}"
        )));
    };
    let Some(method) = contract
        .manifest
        .abi
        .get_method_by_arity(
            ContractBasicMethod::VERIFY,
            ContractBasicMethod::VERIFY_P_COUNT,
        )
        .cloned()
    else {
        return Err(CoreError::invalid_operation(
            "Contract does not have a valid Verify method".to_string(),
        ));
    };
    if method.return_type != ContractParameterType::Boolean {
        return Err(CoreError::invalid_operation(
            "Verify method must return Boolean".to_string(),
        ));
    }
    engine.load_contract_method_arc(contract, &method, CallFlags::READ_ONLY)?;
    Ok(())
}

pub(super) struct VerifiableHashContainer {
    hash: UInt256,
    hash_data: Vec<u8>,
    pub(super) script_hashes: Vec<UInt160>,
}

impl Verifiable for VerifiableHashContainer {
    fn verify(&self) -> bool {
        true
    }
    fn hash(&self) -> neo_primitives::error::PrimitiveResult<UInt256> {
        Ok(self.hash)
    }
    fn hash_data(&self) -> Vec<u8> {
        self.hash_data.clone()
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl VerifiableExt for VerifiableHashContainer {
    fn script_hashes_for_verifying(&self, _snapshot: &PersistenceDataCache) -> Vec<UInt160> {
        self.script_hashes.clone()
    }
}

impl WitnessData for VerifiableHashContainer {
    fn witnesses(&self) -> Vec<&Witness> {
        Vec::new()
    }
    fn witnesses_mut(&mut self) -> Vec<&mut Witness> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_vm::OpCode;

    struct DummyVerifiable {
        hash: UInt256,
        account: UInt160,
        witness: Witness,
    }

    impl Verifiable for DummyVerifiable {
        fn verify(&self) -> bool {
            true
        }
        fn hash(&self) -> neo_primitives::error::PrimitiveResult<UInt256> {
            Ok(self.hash)
        }
        fn hash_data(&self) -> Vec<u8> {
            self.hash.to_bytes()
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    impl VerifiableExt for DummyVerifiable {
        fn script_hashes_for_verifying(&self, _snapshot: &PersistenceDataCache) -> Vec<UInt160> {
            vec![self.account]
        }
    }

    impl WitnessData for DummyVerifiable {
        fn witnesses(&self) -> Vec<&Witness> {
            vec![&self.witness]
        }
        fn witnesses_mut(&mut self) -> Vec<&mut Witness> {
            vec![&mut self.witness]
        }
    }

    #[test]
    fn verify_witness_rejects_non_strict_verification_script() {
        let verification_script = vec![OpCode::PUSH1.byte(), OpCode::RET.byte(), 0xFF];
        let witness = Witness::new_with_scripts(Vec::new(), verification_script);
        let verifiable = DummyVerifiable {
            hash: UInt256::zero(),
            account: witness.script_hash(),
            witness: witness.clone(),
        };
        let snapshot = PersistenceDataCache::new(false);
        let settings = ProtocolSettings::default();

        assert!(
            verify_witness(
                &verifiable,
                &settings,
                &snapshot,
                &verifiable.account,
                &witness,
                100_000_000,
            )
            .is_err(),
            "non-strict trailing invalid opcode 0xFF in verification script must be rejected"
        );
    }

    #[test]
    fn verify_witness_resolves_check_witness_for_non_transaction_containers() {
        let mut sb = neo_vm::ScriptBuilder::new();
        let account = UInt160::from_bytes(&[0x33; 20]).expect("account");
        sb.emit_push(&account.as_bytes());
        sb.emit_syscall("System.Runtime.CheckWitness")
            .expect("CheckWitness");
        sb.emit_opcode(OpCode::RET);
        let verification_script = sb.to_array();
        let witness = Witness::new_with_scripts(Vec::new(), verification_script);
        let verifiable = DummyVerifiable {
            hash: UInt256::zero(),
            account,
            witness: witness.clone(),
        };
        let snapshot = PersistenceDataCache::new(false);
        let settings = ProtocolSettings::default();

        verify_witness(
            &verifiable,
            &settings,
            &snapshot,
            &witness.script_hash(),
            &witness,
            100_000_000,
        )
        .expect("non-transaction container must expose verifying hashes to CheckWitness");

        let mut extensible = neo_protocol::payloads::Extensible::new();
        extensible.sender = account;
        assert_eq!(
            crate::application_engine::WitnessHashResolver::resolve(
                &LedgerWitnessHashResolver,
                &extensible,
                &snapshot,
            ),
            vec![account]
        );
    }
}
