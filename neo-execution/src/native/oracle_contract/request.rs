//! Oracle request method.
//!
//! Migrated from `neo-core/src/smart_contract/native/oracle_contract/request.rs`.
//! Import adaptation: `crate::error::*` → `crate::error::*`;
//! `crate::smart_contract::application_engine::*` →
//! `crate::application_engine::*`; `crate::smart_contract::native::*`
//! → `crate::native::*`; `crate::smart_contract::application_engine_contract::*`
//! → `crate::application_engine_contract::*`;
//! `crate::network::p2p::payloads::*` → `neo_protocol::payloads::*`.

use super::{MAX_PENDING_PER_URL, OracleContract, PendingRequest};
use crate::application_engine::ApplicationEngine;
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::native::{GasToken, contract_management::ContractManagement};
use num_bigint::BigInt;
use num_traits::ToPrimitive;

impl OracleContract {
    pub(super) fn request(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() != 5 {
            return Err(Error::invalid_operation(
                "Invalid argument count".to_string(),
            ));
        }
        let gas_for_response = BigInt::from_signed_bytes_le(&args[4])
            .to_i64()
            .ok_or_else(|| Error::invalid_operation("Invalid gas amount: out of i64 range"))?;
        let user_data_item = engine.native_any_arg(3).cloned();
        self.request_typed(
            engine,
            &args[0],
            Some(&args[1]),
            &args[2],
            user_data_item.as_ref(),
            Some(&args[3]),
            gas_for_response,
        )?;
        Ok(Vec::new())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn request_typed(
        &self,
        engine: &mut ApplicationEngine,
        url_bytes: &[u8],
        filter_bytes: Option<&[u8]>,
        callback_bytes: &[u8],
        user_data_item: Option<&neo_vm::StackItem>,
        user_data_raw: Option<&[u8]>,
        gas_for_response: i64,
    ) -> Result<()> {
        if url_bytes.len() > self.config.max_url_length {
            return Err(Error::invalid_operation("URL too long"));
        }
        let url_str =
            std::str::from_utf8(url_bytes).map_err(|_| Error::invalid_operation("Invalid URL"))?;
        let filter_str = match filter_bytes {
            None => None,
            Some(bytes) => {
                if bytes.len() > self.config.max_filter_length {
                    return Err(Error::invalid_operation("Filter too long"));
                }
                Some(
                    std::str::from_utf8(bytes)
                        .map_err(|_| Error::invalid_operation("Invalid filter"))?,
                )
            }
        };
        if callback_bytes.len() > self.config.max_callback_length {
            return Err(Error::invalid_operation(
                "Callback name too long".to_string(),
            ));
        }
        let callback_str = std::str::from_utf8(callback_bytes)
            .map_err(|_| Error::invalid_operation("Invalid callback"))?;

        if callback_str.starts_with('_') {
            return Err(Error::invalid_operation(
                "Callback cannot start with underscore".to_string(),
            ));
        }
        if gas_for_response < self.config.min_response_gas
            || gas_for_response > self.config.max_response_gas
        {
            return Err(Error::invalid_operation("Invalid gas amount"));
        }
        let url = url_str.to_owned();
        let filter = filter_str.map(str::to_owned);
        let callback = callback_str.to_owned();

        // C# OracleContract.Request parity: charge Request price + gasForResponse and mint
        // immediately after basic parameter validation, before RequestId / IsContract /
        // userData serialization / MAX_PENDING_PER_URL checks.
        let snapshot_arc = engine.snapshot_cache();
        let snapshot = snapshot_arc.as_ref();
        let price = self.get_price_value(snapshot);
        let price_u64 = price
            .to_u64()
            .ok_or_else(|| Error::invalid_operation("Oracle price cannot be converted to u64"))?;
        engine.add_runtime_fee(price_u64)?;
        let gas_for_response_u64 = u64::try_from(gas_for_response)
            .map_err(|_| Error::invalid_operation("gasForResponse cannot be converted to u64"))?;
        engine.add_runtime_fee(gas_for_response_u64)?;
        GasToken::new().mint(engine, &self.hash, &BigInt::from(gas_for_response), false)?;

        let id = self.next_request_id(snapshot)?;

        let calling_contract = engine.get_calling_script_hash().ok_or_else(|| {
            Error::invalid_operation("Oracle request must be invoked by a contract".to_string())
        })?;
        if !ContractManagement::is_contract(snapshot, &calling_contract)? {
            return Err(Error::invalid_operation(
                "Oracle request must be invoked by a contract".to_string(),
            ));
        }

        let user_data = if let Some(item) = user_data_item {
            let mut limits = *engine.execution_limits();
            limits.max_item_size = self.config.max_user_data_length as u32;
            neo_vm::BinarySerializer::serialize(item, &limits)
                .map_err(|e| Error::invalid_operation(format!("Invalid user data: {e}")))?
        } else {
            user_data_raw.unwrap_or_default().to_vec()
        };
        if user_data.len() > self.config.max_user_data_length {
            return Err(Error::invalid_operation("User data too long"));
        }

        let container_tx = engine
            .script_container()
            .and_then(|container| {
                container
                    .as_any()
                    .downcast_ref::<neo_protocol::payloads::Transaction>()
            })
            .ok_or_else(|| {
                Error::invalid_operation(
                    "Oracle request requires a Transaction script container".to_string(),
                )
            })?;
        let mut original_tx_id = container_tx.hash();
        for attr in container_tx.attributes() {
            if let neo_protocol::payloads::TransactionAttribute::OracleResponse(response) = attr
                && let Some(origin_request) = self.read_request(snapshot, response.id)?
            {
                original_tx_id = origin_request.original_tx_id;
                break;
            }
        }

        let url_hash = self.compute_url_hash(&url);
        if self.read_id_list(snapshot, &url_hash)?.len() >= MAX_PENDING_PER_URL {
            return Err(Error::invalid_operation(
                "There are too many pending responses for this url".to_string(),
            ));
        }

        let request = PendingRequest {
            id,
            original_tx_id,
            gas_for_response,
            url,
            filter,
            callback_contract: calling_contract,
            callback_method: callback,
            user_data,
        };

        self.write_request(snapshot, &request)?;
        self.append_request_id(snapshot, &url_hash, id)?;
        self.emit_oracle_request(engine, id, calling_contract, &request)?;

        Ok(())
    }
}
