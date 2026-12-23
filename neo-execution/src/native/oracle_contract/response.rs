//! Oracle finish / response processing.
//!
//! Migrated from `neo-core/src/smart_contract/native/oracle_contract/response.rs`.
//! Import adaptation: `crate::error::*` → `crate::error::*`;
//! `crate::neo_vm::StackItem` → `neo_vm::StackItem`;
//! `crate::network::p2p::payloads::*` → `neo_protocol::payloads::*`;
//! `crate::persistence::PersistenceDataCache` → `neo_storage::persistence::PersistenceDataCache`;
//! `crate::smart_contract::application_engine::*` →
//! `crate::application_engine::*`;
//! `crate::smart_contract::binary_serializer::*` →
//! `crate::binary_serializer::*`.

use super::OracleContract;
use crate::application_engine::ApplicationEngine;
use crate::error::{CoreError as Error, CoreResult as Result};
use neo_protocol::payloads::{
    oracle_response::OracleResponse as TxOracleResponse,
    transaction_attribute::TransactionAttribute,
};
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::StackItem;
use neo_vm::binary_serializer::BinarySerializer;

impl OracleContract {
    pub(super) fn finish(&self, engine: &mut ApplicationEngine) -> Result<Vec<u8>> {
        self.finish_with_vm(engine, None)
    }

    pub(super) fn finish_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
    ) -> Result<Vec<u8>> {
        if engine.invocation_stack_depth() != 2 {
            return Err(Error::invalid_operation(
                "Oracle finish must be invoked from the fixed response script".to_string(),
            ));
        }
        if engine.get_invocation_counter(&self.hash) != 1 {
            return Err(Error::invalid_operation(
                "Oracle finish cannot be re-entered".to_string(),
            ));
        }

        let tx = engine
            .script_container()
            .and_then(|container| {
                container
                    .as_any()
                    .downcast_ref::<neo_protocol::payloads::Transaction>()
            })
            .ok_or_else(|| {
                Error::invalid_operation(
                    "Oracle finish must be invoked within a transaction".to_string(),
                )
            })?;

        let response = tx
            .attributes()
            .iter()
            .find_map(|attr| match attr {
                TransactionAttribute::OracleResponse(attr) => Some(attr.clone()),
                _ => None,
            })
            .ok_or_else(|| Error::invalid_operation("Oracle response attribute missing"))?;

        let snapshot_arc = engine.snapshot_cache();
        let snapshot = snapshot_arc.as_ref();
        self.process_response(engine, vm, snapshot, response)
    }

    fn process_response(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        snapshot: &PersistenceDataCache,
        response: TxOracleResponse,
    ) -> Result<Vec<u8>> {
        let TxOracleResponse { id, code, result } = response;
        if result.len() > self.config.max_response_length {
            return Err(Error::invalid_operation(
                "Response data too long".to_string(),
            ));
        }
        let request = self
            .read_request(snapshot, id)?
            .ok_or_else(|| Error::invalid_operation("Request not found"))?;
        // Neo v3.11.6 (`OracleContract.Finish`, PR #4863): from `HF_Iara`, fault if the
        // original request transaction is missing or any of its signers is blocked in Policy.
        if engine.is_hardfork_enabled(neo_protocol::Hardfork::HfIara) {
            let original = crate::native::LedgerContract::new()
                .get_transaction_state(snapshot, &request.original_tx_id)?
                .ok_or_else(|| {
                    Error::invalid_operation("Original Oracle request transaction not found")
                })?;
            let policy = crate::native::PolicyContract::new();
            for signer in original.transaction().signers() {
                if policy.is_blocked_snapshot(snapshot, &signer.account)? {
                    return Err(Error::invalid_operation(
                        "An original Oracle request signer is blocked",
                    ));
                }
            }
        }
        self.emit_oracle_response(engine, id, &request)?;

        let reference_counter = Some(engine.reference_counter_handle());
        let user_data = BinarySerializer::deserialize(
            &request.user_data,
            engine.execution_limits(),
            reference_counter,
        )
        .map_err(Error::invalid_operation)?;

        let callback_args = vec![
            StackItem::from_byte_string(request.url.into_bytes()),
            user_data,
            StackItem::from_int(code as i32),
            StackItem::from_byte_string(result),
        ];
        match vm {
            Some(vm) => engine.call_from_native_contract_dynamic_with_vm(
                vm,
                &self.hash,
                &request.callback_contract,
                &request.callback_method,
                false,
                callback_args,
            )?,
            None => engine.call_from_native_contract_dynamic(
                &self.hash,
                &request.callback_contract,
                &request.callback_method,
                false,
                callback_args,
            )?,
        }

        Ok(Vec::new())
    }
}
