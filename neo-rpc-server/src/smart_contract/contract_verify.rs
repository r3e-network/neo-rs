use std::str::FromStr;
use std::sync::Arc;

use neo_cryptography::Base64;
use neo_execution::application_engine::ApplicationEngine;
use neo_primitives::CallFlags;
use neo_primitives::ContractParameterType;
use neo_primitives::TriggerType;
use neo_primitives::UInt160;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::witness::Witness;
use serde_json::{Value, json};

use crate::rpc_error::RpcError;
use crate::rpc_server::RpcServer;
use neo_vm::OpCode;

use super::helpers::{
    DEFAULT_RESPONSE_BUDGET_BYTES, final_rpc_vm_state_string, internal_error, invalid_params,
    parse_contract_parameters, parse_signers_and_witnesses, stack_item_to_json_limited,
};

pub(super) fn invoke_contract_verify(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    let script_hash = super::helpers::expect_string_param(params, 0, "invokecontractverify")?;
    let script_hash = UInt160::from_str(&script_hash)
        .map_err(|err| invalid_params(format!("invalid script hash: {err}")))?;

    let parameters = parse_contract_parameters(params.get(1))?;
    let (signers, witnesses) = parse_signers_and_witnesses(server, params.get(2))?;

    let system = server.system();
    let store_cache = system.store_cache();
    let snapshot_cache = Arc::new(store_cache.data_cache().clone());

    let contract =
        neo_execution::native::contract_management::ContractManagement::get_contract_from_snapshot(
            snapshot_cache.as_ref(),
            &script_hash,
        )
        .map_err(|err| internal_error(err.to_string()))?
        .ok_or_else(RpcError::unknown_contract)?;

    let verify_method = contract
        .manifest
        .abi
        .get_method_ref("verify", parameters.len())
        .cloned()
        .ok_or_else(|| {
            RpcError::invalid_contract_verification().with_data(format!(
                "The smart contract {} haven't got verify method.",
                contract.hash
            ))
        })?;

    if verify_method.return_type != ContractParameterType::Boolean {
        return Err(RpcError::invalid_contract_verification()
            .with_data("The verify method doesn't return boolean value."));
    }

    let signers = signers
        .unwrap_or_else(|| vec![Signer::new(script_hash, neo_primitives::WitnessScope::NONE)]);
    let mut witnesses = witnesses.unwrap_or_default();

    let mut invocation_script = Vec::new();
    if !parameters.is_empty() {
        invocation_script = build_verification_invocation_script(&parameters)?;
        if witnesses.is_empty() {
            witnesses.push(Witness::new_with_scripts(
                invocation_script.clone(),
                Vec::new(),
            ));
        }
    }

    let mut tx = Transaction::new();
    tx.set_version(0);
    tx.set_nonce(neo_primitives::random::random_u32());
    tx.set_signers(signers);
    tx.set_attributes(Vec::<TransactionAttribute>::new());
    tx.set_witnesses(witnesses);
    tx.set_script(vec![OpCode::RET.byte()]);

    let tx_container = Arc::new(tx) as Arc<dyn neo_primitives::Verifiable>;
    let mut engine = ApplicationEngine::new(
        TriggerType::Verification,
        Some(tx_container),
        Arc::clone(&snapshot_cache),
        None,
        system.settings_arc(),
        server.settings().max_gas_invoke,
        None,
        neo_execution::native::composition::default_native_services(),
    )
    .map_err(|err| internal_error(err.to_string()))?;

    engine
        .load_contract_method(contract, verify_method, CallFlags::READ_ONLY)
        .map_err(|err| internal_error(err.to_string()))?;
    if !invocation_script.is_empty() {
        engine
            .load_script(invocation_script.clone(), CallFlags::NONE, None)
            .map_err(|err| internal_error(err.to_string()))?;
    }

    engine.set_execution_deadline(Some(
        std::time::Instant::now() + crate::session::DEFAULT_RPC_VM_TIMEOUT,
    ));
    engine.execute_allow_fault();

    let state = final_rpc_vm_state_string(engine.state())?;
    let exception = engine.fault_exception().map_or(Value::Null, |message| {
        Value::String(super::invocation::normalize_fault_message(message))
    });

    let mut stack_items = Vec::new();
    let mut response_budget = DEFAULT_RESPONSE_BUDGET_BYTES;
    for item in engine.result_stack() {
        match stack_item_to_json_limited(
            item,
            None,
            server.settings().max_stack_size,
            &mut response_budget,
        ) {
            Ok(value) => stack_items.push(value),
            Err(err) => {
                stack_items.push(Value::String(format!("error: {err}")));
                if response_budget == 0 {
                    break;
                }
            }
        }
    }

    let result = json!({
        "script": Base64::encode(&invocation_script),
        "state": state,
        "gasconsumed": engine.fee_consumed().to_string(),
        "exception": exception,
        "stack": stack_items,
    });

    Ok(result)
}

fn build_verification_invocation_script(
    parameters: &[neo_execution::ContractParameter],
) -> Result<Vec<u8>, RpcError> {
    let mut builder = neo_vm::ScriptBuilder::new();
    for parameter in parameters.iter().rev() {
        let item = super::helpers::contract_parameter_to_stack_value(parameter)?;
        builder
            .emit_push_stack_value(&item)
            .map_err(|err| internal_error(err.to_string()))?;
    }
    Ok(builder.to_array())
}
