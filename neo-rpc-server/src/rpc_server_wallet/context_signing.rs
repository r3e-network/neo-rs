use super::*;

use super::prepared::TRANSACTION_TYPE_NAME;
use neo_cryptography::{Base64, Crypto, ECCurve, ECPoint, Hex, MerkleTree, Secp256r1Crypto};
use neo_execution::ledger::{
    block_script_hashes_for_verifying, header_script_hashes_for_verifying,
};
use neo_execution::native::ContractManagement;
use neo_execution::{Contract, ContractParameter, ContractParameterValue};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_primitives::{ContractParameterType, UInt256, Verifiable};
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::block::BLOCK_MAX_TX_WIRE_LIMIT;
use neo_protocol::payloads::{Block, Extensible, Header, Transaction};
#[cfg(test)]
use rand::{RngCore, rngs::OsRng};
use std::collections::HashMap;

#[cfg(feature = "admin")]
mod console;
mod context_model;
#[cfg(feature = "admin")]
mod council;
use context_model::ParsedContractContext;
const HEADER_UNSIGNED_WIRE_SIZE: usize = 109;
const EXTENSIBLE_TYPE_NAME: &str = "Neo.Network.P2P.Payloads.ExtensiblePayload";
const BLOCK_TYPE_NAME: &str = "Neo.Network.P2P.Payloads.Block";
const HEADER_TYPE_NAME: &str = "Neo.Network.P2P.Payloads.Header";
const MAX_EXTENSIBLE_CATEGORY_LEN: usize = 32;
const MAX_EXTENSIBLE_DATA_LEN: usize = 0x0100_0000;

pub(super) fn parameter_type_name(ty: ContractParameterType) -> &'static str {
    match ty {
        ContractParameterType::Any => "Any",
        ContractParameterType::Boolean => "Boolean",
        ContractParameterType::Integer => "Integer",
        ContractParameterType::ByteArray => "ByteArray",
        ContractParameterType::String => "String",
        ContractParameterType::Hash160 => "Hash160",
        ContractParameterType::Hash256 => "Hash256",
        ContractParameterType::PublicKey => "PublicKey",
        ContractParameterType::Signature => "Signature",
        ContractParameterType::Array => "Array",
        ContractParameterType::Map => "Map",
        ContractParameterType::InteropInterface => "InteropInterface",
        ContractParameterType::Void => "Void",
    }
}

fn is_valid_parameter_type(ty: &str) -> bool {
    matches!(
        ty,
        "Boolean"
            | "Integer"
            | "ByteArray"
            | "String"
            | "Hash160"
            | "Hash256"
            | "PublicKey"
            | "Signature"
            | "Array"
            | "Map"
            | "Void"
            | "Any"
            | "InteropInterface"
    )
}

fn build_message_payload(salt_hex_lower: &str, message: &str) -> Result<Vec<u8>, RpcError> {
    let mut param_bytes = Vec::with_capacity(salt_hex_lower.len() + message.len());
    param_bytes.extend_from_slice(salt_hex_lower.as_bytes());
    param_bytes.extend_from_slice(message.as_bytes());

    let mut writer = BinaryWriter::new();
    writer
        .write_bytes(&[0x01, 0x00, 0x01, 0xF0])
        .map_err(|err| internal_error(err.to_string()))?;
    writer
        .write_var_bytes(&param_bytes)
        .map_err(|err| internal_error(err.to_string()))?;
    writer
        .write_u16(0)
        .map_err(|err| internal_error(err.to_string()))?;
    Ok(writer.into_bytes())
}

fn message_sign_data(payload: &[u8], network: u32, avoid_signature_replay: bool) -> Vec<u8> {
    if !avoid_signature_replay {
        return payload.to_vec();
    }
    let hash = Crypto::hash256(payload);
    let mut sign_data = Vec::with_capacity(4 + hash.len());
    sign_data.extend_from_slice(&network.to_le_bytes());
    sign_data.extend_from_slice(&hash);
    sign_data
}

fn required_csharp_string_arg(
    params: &[Value],
    index: usize,
    name: &str,
) -> Result<String, RpcError> {
    let val = crate::rpc_helpers::required_read_param(params, index, name)?;
    neo_primitives::codec::json::as_csharp_string(val).ok_or_else(|| {
        invalid_params(format!(
            "Invalid System.String value: {}",
            crate::rpc_helpers::preview_value(val)
        ))
    })
}

fn parse_avoid_replay_arg(params: &[Value], index: usize) -> Result<bool, RpcError> {
    match params.get(index) {
        None | Some(Value::Null) => Ok(false),
        Some(value) => Ok(neo_primitives::codec::json::as_csharp_boolean(value)),
    }
}

impl RpcServerWallet {
    /// Signs a pending `ContractParametersContext` JSON object with unlocked keys in the wallet
    /// (mirrors C# `RpcServer.Wallet.cs` `[RpcMethod] Sign`).
    pub(super) fn sign(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let wallet = Self::require_wallet(server)?;
        let Some(Value::Object(context_obj)) = params.first() else {
            return Err(invalid_params(
                "You must input JSON object pending signature data.",
            ));
        };

        let store = server
            .system()
            .try_read_snapshot()
            .map_err(internal_error)?;
        let snapshot = store.data_cache();
        let mut context = ParsedContractContext::from_json(context_obj, snapshot)
            .map_err(|err| invalid_params(format!("Invalid signature context: {err}")))?;

        let expected_network = server.system().settings().network;
        if context.network != expected_network {
            return Err(invalid_params(format!(
                "Network mismatch. Expected {expected_network}, got {}.",
                context.network
            )));
        }

        let sign_data = context
            .verifiable
            .sign_data(context.network)
            .map_err(|err| internal_error(format!("Failed to compute signing payload: {err}")))?;

        let sign_for_account = |verifiable: &context_model::ParsedVerifiable,
                                key_account_hash: UInt160,
                                key_account: &dyn neo_wallets::WalletAccount|
         -> Result<Option<Vec<u8>>, RpcError> {
            if let Some(runtime) = server.signer_runtime() {
                // Skip watch-only wallet accounts that have neither a local key
                // nor a binding in the unified signer runtime (matching C#
                // `RpcServer.Wallet.cs` `Sign` semantics instead of aborting
                // multisig signing with `-32603 Internal Error`).
                if !key_account.has_key()
                    && runtime
                        .resolve_key(
                            &key_account_hash.to_string(),
                            &neo_keystore::SignPurpose::Transaction,
                        )
                        .is_err()
                {
                    return Ok(None);
                }
                match verifiable {
                    context_model::ParsedVerifiable::Transaction(tx) => {
                        Self::produce_signature(server, &wallet, tx, key_account_hash, &sign_data)
                            .map(Some)
                    }
                    _ => Err(RpcError::access_denied().with_data(
                        "RPC context signing via unified signer service only permits Transaction payloads.",
                    )),
                }
            } else {
                #[cfg(not(test))]
                {
                    let _ = (verifiable, key_account_hash, key_account);
                    Err(internal_error(
                        "RPC wallet signing requires the unified signer service".to_string(),
                    ))
                }
                #[cfg(test)]
                {
                    let _ = verifiable;
                    if !key_account.has_key() {
                        return Ok(None);
                    }
                    let Some(key_pair) = key_account.get_key() else {
                        return Ok(None);
                    };
                    key_pair
                        .sign(&sign_data)
                        .map(Some)
                        .map_err(|err| internal_error(err.to_string()))
                }
            }
        };

        let mut any_signed = false;
        let script_hashes = context.script_hashes.clone();
        for script_hash in script_hashes {
            if let Some(account) = wallet.get_account(&script_hash) {
                if account.is_locked() {
                    continue;
                }
                if let Some(contract) = account.contract().cloned()
                    && let Some((mut m, points)) =
                        ContractHelper::parse_multi_sig_contract(&contract.script)
                {
                    for point_bytes in points {
                        let redeem = ContractHelper::signature_redeem_script(&point_bytes);
                        let key_account_hash = UInt160::from_script(&redeem);
                        let Some(key_account) = wallet.get_account(&key_account_hash) else {
                            continue;
                        };
                        if key_account.is_locked() {
                            continue;
                        }
                        let Some(signature) = sign_for_account(
                            &context.verifiable,
                            key_account_hash,
                            key_account.as_ref(),
                        )?
                        else {
                            continue;
                        };
                        let added = context.add_signature(&contract, &point_bytes, signature)?;
                        if added {
                            m = m.saturating_sub(1);
                            any_signed = true;
                        }
                        if context.is_completed() || m == 0 {
                            break;
                        }
                    }
                    continue;
                } else if let Some(contract) = account.contract().cloned()
                    && ContractHelper::is_signature_contract(&contract.script)
                {
                    let pubkey_bytes = super::signing::signature_contract_pubkey(&contract.script)?;
                    if let Some(signature) =
                        sign_for_account(&context.verifiable, script_hash, account.as_ref())?
                    {
                        let added = context.add_signature(&contract, &pubkey_bytes, signature)?;
                        any_signed |= added;
                        continue;
                    }
                }
            }

            any_signed |= context.add_with_script_hash(snapshot, script_hash);
        }

        if !any_signed {
            return Err(RpcError::bad_request().with_data("Non-existent private key in wallet."));
        }

        Ok(context.to_json())
    }

    /// Signs a salted message payload with all unlocked non-multisig accounts in the open wallet
    /// (mirrors C# `RpcServer.Wallet.cs` `SignMsg`).
    pub(super) fn sign_msg(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let message = required_csharp_string_arg(params, 0, "message")?;
        let avoid_signature_replay = parse_avoid_replay_arg(params, 1)?;
        let wallet = Self::require_wallet(server)?;
        if server.signer_runtime().is_some() {
            return Err(RpcError::access_denied().with_data(
                "signmsg is disabled while the unified signer service enforces transaction signing policies.",
            ));
        }
        #[cfg(not(test))]
        {
            let _ = (message, avoid_signature_replay, wallet);
            Err(internal_error(
                "RPC wallet signing requires the unified signer service".to_string(),
            ))
        }
        #[cfg(test)]
        {
            let mut salt_bytes = [0u8; 16];
            OsRng.fill_bytes(&mut salt_bytes);
            let salt_hex = Hex::encode(salt_bytes);

            let payload = build_message_payload(&salt_hex, &message)?;
            let network = server.system().settings().network;
            let sign_data = message_sign_data(&payload, network, avoid_signature_replay);

            let mut signatures = Vec::new();
            for account in wallet.get_accounts() {
                if !account.has_key() || account.is_locked() {
                    continue;
                }
                let Some(contract) = account.contract() else {
                    continue;
                };
                if ContractHelper::is_multi_sig_contract(&contract.script) {
                    continue;
                }
                let Some(key_pair) = account.get_key() else {
                    continue;
                };
                let signature = key_pair
                    .sign(&sign_data)
                    .map_err(|err| internal_error(err.to_string()))?;
                signatures.push(json!({
                    "address": account.address(),
                    "publickey": Hex::encode(key_pair.compressed_public_key()),
                    "signature": Hex::encode(signature),
                    "salt": salt_hex,
                }));
            }

            let mode = if avoid_signature_replay {
                "Sign(SHA256(network || Hash256(payload)))"
            } else {
                "Sign(payload)"
            };

            Ok(json!({
                "curve": "secp256r1",
                "algorithm": "payload = 010001f0 + VarBytes(Salt + Message) + 0000",
                "mode": mode,
                "payload": Hex::encode(&payload),
                "signatures": signatures,
            }))
        }
    }

    /// Verifies a message signature created by `signmsg` (mirrors C# `RpcServer.Wallet.cs` `VerifyMsg`).
    pub(super) fn verify_msg(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let message = required_csharp_string_arg(params, 0, "message")?;
        let signature_hex = required_csharp_string_arg(params, 1, "signature")?;
        let public_key_hex = required_csharp_string_arg(params, 2, "publicKey")?;
        let salt = required_csharp_string_arg(params, 3, "salt")?;
        let avoid_signature_replay = parse_avoid_replay_arg(params, 4)?;

        let pubkey_raw = Hex::try_decode(&public_key_hex)
            .map_err(|_| invalid_params("Invalid public key format"))?;
        let pub_key = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &pubkey_raw)
            .map_err(|_| invalid_params("Invalid public key format"))?;
        let pub_compressed = pub_key
            .encode_point(true)
            .map_err(|_| invalid_params("Invalid public key format"))?;

        let signature_bytes = Hex::try_decode(&signature_hex)
            .map_err(|_| invalid_params("Invalid signature format (must be hex string)"))?;

        if salt.is_empty() {
            return Err(invalid_params("Salt cannot be empty"));
        }

        let salt_hex = salt.to_ascii_lowercase();
        let payload = build_message_payload(&salt_hex, &message)?;
        let network = server.system().settings().network;
        let sign_data = message_sign_data(&payload, network, avoid_signature_replay);

        let is_valid = signature_bytes
            .as_slice()
            .try_into()
            .ok()
            .and_then(|sig_arr: &[u8; 64]| {
                Secp256r1Crypto::verify(&sign_data, sig_arr, &pub_compressed).ok()
            })
            .unwrap_or(false);

        let redeem_script = ContractHelper::signature_redeem_script(&pub_compressed);
        let script_hash = UInt160::from_script(&redeem_script);
        let address =
            WalletHelper::to_address(&script_hash, server.system().settings().address_version);

        Ok(json!({
            "address": address,
            "publickey": Hex::encode(&pub_compressed),
            "signature": signature_hex,
            "salt": salt_hex,
            "status": if is_valid { "Valid" } else { "Invalid" },
        }))
    }
}
