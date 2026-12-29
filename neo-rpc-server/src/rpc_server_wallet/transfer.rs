use super::*;

use super::prepared::AssetDescriptor;
use crate::rpc_helpers::{decode_read_bytes, required_read_param};
use neo_execution::application_engine::TEST_MODE_GAS;

impl RpcServerWallet {
    pub(super) fn calculate_network_fee(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        let raw = decode_read_bytes(required_read_param(params, 0, "tx")?)?;
        let transaction =
            Transaction::from_bytes(&raw).map_err(|_| invalid_params("Invalid tx."))?;
        let system = server.system();
        let store = system.try_read_snapshot().map_err(internal_error)?;
        // Keep fee estimation stateless so an unauthenticated `calculatenetworkfee`
        // caller cannot probe keys held by the node's open wallet.
        let fee = tx_builder::calculate_network_fee_with_wallet(
            &transaction,
            store.data_cache(),
            system.settings(),
            None,
            TEST_MODE_GAS,
        )
        .map_err(|err| RpcError::internal_server_error().with_data(err))?;
        Ok(json!({ "networkfee": fee.to_string() }))
    }

    pub(super) fn send_from(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let _ = Self::require_wallet(server)?;
        let asset = parse_uint160(params, 0, "sendfrom")?;
        let from_hash =
            Self::parse_script_hash(server, &expect_string_param(params, 1, "sendfrom")?)?;
        let to_hash =
            Self::parse_script_hash(server, &expect_string_param(params, 2, "sendfrom")?)?;
        let amount = parse_transfer_amount(params, 3, "sendfrom")?;
        let signers = Self::parse_optional_signers(server, params, 4)?;
        Self::process_transfer(
            server,
            asset,
            Some(from_hash),
            to_hash,
            amount,
            signers.as_deref(),
        )
        .map_err(Self::send_from_transfer_error)
    }

    pub(super) fn send_to_address(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let _ = Self::require_wallet(server)?;
        let asset = parse_uint160(params, 0, "sendtoaddress")?;
        let to_hash =
            Self::parse_script_hash(server, &expect_string_param(params, 1, "sendtoaddress")?)?;
        let amount = parse_transfer_amount(params, 2, "sendtoaddress")?;
        let signers = Self::parse_optional_signers(server, params, 3)?;
        Self::process_transfer(server, asset, None, to_hash, amount, signers.as_deref())
            .map_err(Self::invalid_operation_transfer_error)
    }

    pub(super) fn send_many(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let wallet = Self::require_wallet(server)?;
        if params.is_empty() {
            return Err(invalid_params("sendmany requires at least one argument"));
        }
        let mut from: Option<UInt160> = None;
        let mut index = 0;
        if params[0].is_string() {
            from = Some(Self::parse_script_hash(
                server,
                &expect_string_param(params, 0, "sendmany")?,
            )?);
            index = 1;
        }

        let outputs_value = params.get(index).cloned().unwrap_or(Value::Null);
        let outputs_array = outputs_value.as_array().ok_or_else(|| {
            invalid_params(format!(
                "Invalid 'to' parameter: {}",
                crate::rpc_helpers::preview_value(&outputs_value)
            ))
        })?;
        if outputs_array.is_empty() {
            return Err(invalid_params("Argument 'to' can't be empty."));
        }

        let signers = Self::parse_optional_signers(server, params, index + 1)?;

        let store = server
            .system()
            .try_read_snapshot()
            .map_err(internal_error)?;
        let settings = Arc::new(server.system().settings().clone());
        let descriptor_cache =
            |asset: &UInt160| AssetDescriptor::new(store.data_cache(), &settings, *asset);

        let transfers = outputs_array
            .iter()
            .enumerate()
            .map(|(i, entry)| Self::parse_send_many_output(server, &descriptor_cache, i, entry))
            .collect::<Result<Vec<_>, _>>()?;
        drop(store);

        Self::build_and_relay(server, &wallet, &transfers, from, signers.as_deref())
            .map_err(Self::invalid_operation_transfer_error)
    }

    pub(super) fn cancel_transaction(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        let txid = parse_uint256(params, 0, "canceltransaction")?;
        let signers_value = params
            .get(1)
            .ok_or_else(|| invalid_params("canceltransaction requires signers"))?;
        let signers_array = signers_value
            .as_array()
            .ok_or_else(|| invalid_params("canceltransaction signers must be an array"))?;
        if signers_array.is_empty() {
            return Err(RpcError::bad_request().with_data("No signer."));
        }
        if signers_array.len() > MAX_TRANSACTION_ATTRIBUTES {
            return Err(invalid_params("Max allowed signers exceeded."));
        }

        let mut signers = Vec::with_capacity(signers_array.len());
        for entry in signers_array {
            let address = entry
                .as_str()
                .ok_or_else(|| invalid_params("canceltransaction signers must be strings"))?;
            let hash = Self::parse_script_hash(server, address)?;
            signers.push(Signer::new(hash, WitnessScope::NONE));
        }

        let wallet = Self::require_wallet(server)?;
        let store = server
            .system()
            .try_read_snapshot()
            .map_err(internal_error)?;
        let ledger = LedgerContract::new();
        let snapshot = store.data_cache();
        if ledger
            .get_transaction_state(snapshot, &txid)
            .map_err(|err| internal_error(err.to_string()))?
            .is_some()
        {
            return Err(RpcError::already_exists()
                .with_data("This tx is already confirmed, can't be cancelled."));
        }

        let conflict_attr = TransactionAttribute::Conflicts(Conflicts::new(txid));
        let script = vec![OpCode::RET.byte()];
        let snapshot_arc = Arc::new(snapshot.clone());
        let mut tx = tx_builder::make_transaction(
            wallet.as_ref(),
            snapshot_arc.as_ref(),
            &script,
            Some(signers[0].account),
            Some(&signers),
            Some(std::slice::from_ref(&conflict_attr)),
            server.system().settings(),
            None,
            server.settings().max_gas_invoke,
        )
        .map_err(|_| RpcError::insufficient_funds())?;

        if let Some(conflict_tx) = server.system().mempool().lock().try_get(&txid) {
            let bumped = tx
                .network_fee()
                .max(conflict_tx.network_fee())
                .saturating_add(1);
            tx.set_network_fee(bumped);
        } else if let Some(extra_val) = params.get(2).filter(|v| !v.is_null()) {
            let extra_fee_owned: String;
            let extra_fee = match extra_val {
                Value::String(s) => s.as_str(),
                Value::Number(n) => {
                    extra_fee_owned = n.to_string();
                    extra_fee_owned.as_str()
                }
                _ => return Err(invalid_params("Incorrect amount format.")),
            };
            let decimals = GasToken::new().decimals();
            let (ok, fee) = BigDecimal::try_parse(extra_fee, decimals);
            let fee_amount = fee
                .value()
                .to_i64()
                .ok_or_else(|| invalid_params("Incorrect amount format."))?;
            if !ok || fee.sign() <= 0 {
                return Err(invalid_params("Incorrect amount format."));
            }
            tx.set_network_fee(tx.network_fee().saturating_add(fee_amount));
        }

        Self::sign_and_relay(server, &wallet, tx, snapshot_arc)
            .map_err(|err| Self::map_insufficient_funds(err, |_| RpcError::insufficient_funds()))
    }

    fn parse_send_many_output(
        server: &RpcServer,
        descriptor_cache: &impl Fn(&UInt160) -> Result<AssetDescriptor, String>,
        index: usize,
        entry: &Value,
    ) -> Result<TransferOutput, RpcError> {
        let obj = entry
            .as_object()
            .ok_or_else(|| invalid_params(format!("Invalid 'to' parameter at {index}.")))?;
        let asset_str = obj
            .get("asset")
            .and_then(|value| value.as_str())
            .ok_or_else(|| invalid_params(format!("no 'asset' parameter at 'to[{index}]'.")))?;
        let asset = UInt160::from_str(asset_str).map_err(|err| {
            invalid_params(format!(
                "invalid asset {}: {err}",
                crate::rpc_helpers::preview_text(asset_str)
            ))
        })?;
        let descriptor = descriptor_cache(&asset).map_err(invalid_params)?;
        let raw_value = obj
            .get("value")
            .filter(|value| !value.is_null())
            .ok_or_else(|| invalid_params(format!("no 'value' parameter at 'to[{index}]'.")))?;
        let amount_int = parse_send_many_amount(raw_value)
            .ok_or_else(|| invalid_params(format!("Invalid 'to' parameter at {index}.")))?;
        let value = BigDecimal::new(amount_int, descriptor.decimals);
        if value.sign() <= 0 {
            return Err(invalid_params(format!(
                "Amount of '{asset}' can't be negative."
            )));
        }
        let address_str = obj
            .get("address")
            .and_then(|value| value.as_str())
            .ok_or_else(|| invalid_params(format!("no 'address' parameter at 'to[{index}]'.")))?;
        let to_hash = Self::parse_script_hash(server, address_str)?;
        Ok(TransferOutput {
            asset_id: asset,
            value,
            script_hash: to_hash,
            data: None,
        })
    }

    fn send_from_transfer_error(err: RpcError) -> RpcError {
        Self::map_insufficient_funds(err, |_| {
            RpcError::invalid_request().with_data("Can not process this request.")
        })
    }

    fn invalid_operation_transfer_error(err: RpcError) -> RpcError {
        Self::map_insufficient_funds(err, |rpc_error| {
            RpcError::internal_server_error().with_data(rpc_error.error_message())
        })
    }

    fn map_insufficient_funds(
        err: RpcError,
        map_insufficient: impl FnOnce(RpcError) -> RpcError,
    ) -> RpcError {
        let rpc_error: RpcError = err;
        if rpc_error.code() == RpcError::insufficient_funds_wallet().code() {
            map_insufficient(rpc_error)
        } else {
            rpc_error
        }
    }

    fn process_transfer(
        server: &RpcServer,
        asset: UInt160,
        from: Option<UInt160>,
        to: UInt160,
        amount_int: BigInt,
        signers: Option<&[Signer]>,
    ) -> Result<Value, RpcError> {
        let wallet = Self::require_wallet(server)?;
        let store = server
            .system()
            .try_read_snapshot()
            .map_err(internal_error)?;
        let settings = Arc::new(server.system().settings().clone());
        let descriptor =
            AssetDescriptor::new(store.data_cache(), &settings, asset).map_err(invalid_params)?;
        drop(store);
        let value = BigDecimal::new(amount_int, descriptor.decimals);
        if value.sign() <= 0 {
            return Err(invalid_params("Amount can't be negative."));
        }

        let transfer = TransferOutput {
            asset_id: asset,
            value,
            script_hash: to,
            data: None,
        };

        let tx_json = Self::build_and_relay(server, &wallet, &[transfer], from, signers)?;
        Ok(tx_json)
    }

    fn build_and_relay(
        server: &RpcServer,
        wallet: &Arc<dyn CoreWallet>,
        outputs: &[TransferOutput],
        from: Option<UInt160>,
        signers: Option<&[Signer]>,
    ) -> Result<Value, RpcError> {
        let store = server
            .system()
            .try_read_snapshot()
            .map_err(internal_error)?;
        let snapshot_arc = Arc::new(store.data_cache().clone());
        drop(store);
        let tx = tx_builder::make_transfer_transaction(
            wallet.as_ref(),
            snapshot_arc.as_ref(),
            outputs,
            from,
            signers,
            server.system().settings(),
            None,
            server.settings().max_gas_invoke,
        )
        .map_err(Self::wallet_failure)?;

        Self::sign_and_relay(server, wallet, tx, snapshot_arc)
    }
}

const MAX_DECIMAL_TEXT_LEN: usize = 1024;

fn parse_transfer_amount(params: &[Value], index: usize, method: &str) -> Result<BigInt, RpcError> {
    let val = params
        .get(index)
        .filter(|v| matches!(v, Value::String(_) | Value::Number(_)))
        .ok_or_else(|| {
            invalid_params(format!(
                "{method} expects string or number parameter {}",
                index + 1
            ))
        })?;
    parse_send_many_amount(val).ok_or_else(|| invalid_params("Invalid amount."))
}

fn parse_send_many_amount(value: &Value) -> Option<BigInt> {
    match value {
        Value::String(s) => parse_strict_bigint(s),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(BigInt::from(i))
            } else if let Some(u) = n.as_u64() {
                Some(BigInt::from(u))
            } else {
                let f = n.as_f64()?;
                (f.is_finite() && f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0)
                    .then(|| parse_strict_bigint(&format!("{f:.0}")))?
            }
        }
        _ => None,
    }
}

fn parse_strict_bigint(text: &str) -> Option<BigInt> {
    let trimmed = text.trim();
    if trimmed.len() > MAX_DECIMAL_TEXT_LEN {
        return None;
    }
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    BigInt::from_str(trimmed).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_many_amount_accepts_strings_and_integers() {
        assert_eq!(
            parse_send_many_amount(&json!("100")),
            Some(BigInt::from(100))
        );
        assert_eq!(parse_send_many_amount(&json!(100)), Some(BigInt::from(100)));
        assert_eq!(parse_send_many_amount(&json!(-5)), Some(BigInt::from(-5)));
        assert_eq!(parse_send_many_amount(&json!(1.0)), Some(BigInt::from(1)));
        assert_eq!(parse_send_many_amount(&json!(1.5)), None);
        assert_eq!(parse_send_many_amount(&json!(true)), None);
        assert_eq!(parse_send_many_amount(&json!(null)), None);
        let huge = "9".repeat(MAX_DECIMAL_TEXT_LEN + 1);
        assert_eq!(parse_strict_bigint(&huge), None);
        assert_eq!(
            parse_transfer_amount(&[json!(42)], 0, "sendtoaddress").unwrap(),
            BigInt::from(42)
        );
        assert!(parse_transfer_amount(&[json!(1.5)], 0, "sendfrom").is_err());
    }
}
