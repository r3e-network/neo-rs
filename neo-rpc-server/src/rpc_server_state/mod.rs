//! State Service RPC endpoints backed by the canonical `neo-state-service` store.
//!
//! `getstateroot` / `getstateheight` expose the persisted roots; `getproof`,
//! `verifyproof` and `getstate` serve and check MPT state proofs in the C#
//! StateService wire format, which is what light clients verify against a
//! header's state root. `findstates` and `getunclaimedgas` are not registered.

use neo_primitives::{UInt160, UInt256};
use neo_state_service::{
    StateProofError, StateRoot,
    commit_handlers::{read_state_root_record, read_validated_state_root_record},
    proofs::{
        get_proof as build_state_proof, get_state as read_state_value,
        verify_proof as check_state_proof,
    },
};
use serde_json::{Map, Value, json};
use std::str::FromStr;
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};

use super::rpc_error::RpcError;
use super::rpc_exception::RpcException;
use super::rpc_helpers::internal_error;
use super::rpc_server::{RpcHandler, RpcServer};

/// State Service RPC implementation.
pub struct RpcServerState;

impl RpcServerState {
    /// Registers the state-root and state-proof methods backed by the canonical
    /// state store.
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "getstateroot" => Self::get_state_root,
            "getstateheight" => Self::get_state_height,
            "getproof" => Self::get_proof,
            "verifyproof" => Self::verify_proof,
            "getstate" => Self::get_state,
        ]
    }

    /// Returns a base64 MPT proof for one storage key at one state root.
    ///
    /// Parameters: root hash (`UInt256`), script hash (`UInt160`), key (base64).
    pub fn get_proof(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        Self::ensure_state_service(server)?;
        if params.len() != 3 {
            return Err(Self::invalid_params(
                "getproof expects root hash, script hash and key",
            ));
        }
        let root_hash = Self::parse_root_hash(params, 0)?;
        let script_hash = Self::parse_script_hash(params, 1)?;
        let key = Self::parse_base64(params, 2, "Invalid key")?;
        let store = server.system().store_cache();
        let proof =
            build_state_proof(&store, root_hash, &script_hash, &key).map_err(Self::proof_error)?;
        Ok(Value::String(STANDARD.encode(proof)))
    }

    /// Verifies a base64 MPT proof against a state root and returns the proven
    /// value as base64.
    ///
    /// Parameters: root hash (`UInt256`), proof (base64). Needs no store: the
    /// proof carries every node it relies on.
    pub fn verify_proof(_server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        if params.len() != 2 {
            return Err(Self::invalid_params(
                "verifyproof expects root hash and proof",
            ));
        }
        let root_hash = Self::parse_root_hash(params, 0)?;
        let proof = Self::parse_base64(params, 1, "Invalid proof")?;
        let value = check_state_proof(root_hash, &proof).map_err(Self::proof_error)?;
        Ok(Value::String(STANDARD.encode(value)))
    }

    /// Returns one storage value at one state root as base64, without a proof.
    ///
    /// Parameters: root hash (`UInt256`), script hash (`UInt160`), key (base64).
    pub fn get_state(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        Self::ensure_state_service(server)?;
        if params.len() != 3 {
            return Err(Self::invalid_params(
                "getstate expects root hash, script hash and key",
            ));
        }
        let root_hash = Self::parse_root_hash(params, 0)?;
        let script_hash = Self::parse_script_hash(params, 1)?;
        let key = Self::parse_base64(params, 2, "Invalid key")?;
        let store = server.system().store_cache();
        let value =
            read_state_value(&store, root_hash, &script_hash, &key).map_err(Self::proof_error)?;
        Ok(Value::String(STANDARD.encode(value)))
    }

    fn invalid_params(message: &str) -> RpcException {
        RpcException::from(RpcError::invalid_params().with_data(message))
    }

    /// Reads the string at `index`, reporting it with the C# StateService
    /// message when it is missing or not a string.
    fn param_text(params: &[Value], index: usize, label: &str) -> Result<String, RpcException> {
        let value = params.get(index).unwrap_or(&Value::Null);
        match value.as_str() {
            Some(text) => Ok(text.to_string()),
            None => Err(Self::invalid_params(&format!("{label}: {value}"))),
        }
    }

    fn parse_root_hash(params: &[Value], index: usize) -> Result<UInt256, RpcException> {
        let text = Self::param_text(params, index, "Invalid root hash")?;
        UInt256::from_str(text.trim())
            .map_err(|_| Self::invalid_params(&format!("Invalid root hash: {text}")))
    }

    fn parse_script_hash(params: &[Value], index: usize) -> Result<UInt160, RpcException> {
        let text = Self::param_text(params, index, "Invalid script hash")?;
        UInt160::from_str(text.trim())
            .map_err(|_| Self::invalid_params(&format!("Invalid script hash: {text}")))
    }

    fn parse_base64(params: &[Value], index: usize, label: &str) -> Result<Vec<u8>, RpcException> {
        let text = Self::param_text(params, index, label)?;
        STANDARD
            .decode(text.trim())
            .map_err(|_| Self::invalid_params(&format!("{label}: {text}")))
    }

    /// Maps a proof failure to the StateService RPC error with the same meaning.
    fn proof_error(error: StateProofError) -> RpcException {
        let rpc_error = match error {
            StateProofError::UnknownStateRoot => RpcError::unknown_state_root(),
            StateProofError::UnknownContract => RpcError::unknown_contract(),
            StateProofError::UnknownStorageItem => RpcError::unknown_storage_item(),
            StateProofError::InvalidKey => {
                return Self::invalid_params("Invalid key: longer than the trie allows");
            }
            StateProofError::MalformedProof => RpcError::invalid_proof(),
            StateProofError::InvalidProof => RpcError::invalid_proof(),
            StateProofError::Storage(detail) => return internal_error(detail),
        };
        RpcException::from(rpc_error)
    }

    /// Returns the state root at one block height, as `getstateroot`.
    ///
    /// The root the validators signed when the node has accepted one for that
    /// height (what light clients check), otherwise the root this node computed,
    /// without a witness.
    pub fn get_state_root(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        Self::ensure_state_service(server)?;
        if params.len() != 1 {
            return Err(RpcException::from(
                RpcError::invalid_params().with_data("getstateroot expects exactly one index"),
            ));
        }
        let index = params[0]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| {
                RpcException::from(
                    RpcError::invalid_params().with_data("index parameter required (block height)"),
                )
            })?;

        let cache = server.system().store_cache();
        let state_root =
            match read_validated_state_root_record(&cache, index).map_err(internal_error)? {
                Some(root) => Some(root),
                None => read_state_root_record(&cache, index).map_err(internal_error)?,
            }
            .ok_or_else(|| RpcException::from(RpcError::unknown_state_root()))?;
        Ok(Self::state_root_to_json(&state_root))
    }

    /// Returns independent local and quorum-validated state-root heights.
    pub fn get_state_height(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        if !params.is_empty() {
            return Err(RpcException::from(
                RpcError::invalid_params().with_data("getstateheight expects no parameters"),
            ));
        }
        let state_store = Self::ensure_state_service(server)?;
        Ok(json!({
            "localrootindex": state_store.local_root_index(),
            "validatedrootindex": state_store.validated_root_index(),
        }))
    }

    fn ensure_state_service(
        server: &RpcServer,
    ) -> Result<Arc<dyn neo_state_service::StateStoreService>, RpcException> {
        server
            .system()
            .state_store_typed()
            .map_err(internal_error)?
            .ok_or_else(|| {
                RpcException::from(
                    RpcError::method_not_found().with_data("State service not available"),
                )
            })
    }

    fn state_root_to_json(state_root: &StateRoot) -> Value {
        let mut object = Map::new();
        object.insert("version".to_string(), json!(state_root.version));
        object.insert("index".to_string(), json!(state_root.index));
        object.insert(
            "roothash".to_string(),
            json!(state_root.root_hash.to_string()),
        );
        let witnesses = state_root.witness.as_ref().map_or_else(
            || json!([]),
            |witness| {
                use base64::{Engine as _, engine::general_purpose::STANDARD};
                json!([{
                    "invocation": STANDARD.encode(witness.invocation_script()),
                    "verification": STANDARD.encode(witness.verification_script()),
                }])
            },
        );
        object.insert("witnesses".to_string(), witnesses);
        Value::Object(object)
    }
}

#[cfg(test)]
mod tests;
