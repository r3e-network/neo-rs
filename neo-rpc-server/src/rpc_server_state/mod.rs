//! State Service RPC endpoints backed by the canonical `neo-state-service` store.
//!
//! `getstateroot` / `getstateheight` expose the persisted roots; `getproof`,
//! `verifyproof`, `getstate` and `findstates` serve and check MPT state proofs
//! in the C# StateService wire format, which is what light clients verify
//! against a header's state root. `getunclaimedgas` lives in smart-contract RPCs.

use neo_cryptography::Base64;
use neo_primitives::{UInt160, UInt256};
use neo_system::state_service::{
    DEFAULT_MAX_HISTORY_REPLAY_BLOCKS, FlatHistoryFallback, FlatHistoryStore, StateProofError,
    StateRoot,
    commit_handlers::{read_state_root_record, read_validated_state_root_record},
    proofs::{
        MAX_FIND_STATES_RESULTS, find_states_with_history as scan_state_values,
        get_proof_with_history as build_state_proof, get_state_with_history as read_state_value,
        verify_proof as check_state_proof,
    },
};
use serde_json::{Map, Value, json};
use std::str::FromStr;
use std::sync::Arc;

use super::rpc_error::RpcError;
use super::rpc_helpers::{decode_trimmed_base64_text, internal_error, invalid_params};
use super::rpc_server::{RpcHandler, RpcServer};

/// State Service RPC implementation.
#[derive(Debug)]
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
            "findstates" => Self::find_states,
            "experimental_getstoragewithproof" => Self::get_storage_with_proof,
        ]
        .into_iter()
        .map(|h| {
            if matches!(
                h.descriptor().name.as_str(),
                "getstateheight" | "getstateroot"
            ) {
                h.with_inline_safe()
            } else {
                h
            }
        })
        .collect()
    }

    fn history_args(
        system: &neo_system::NeoSystem,
    ) -> (
        Option<UInt256>,
        Option<u32>,
        Option<&neo_system::state_service::StateUndoRing>,
        Option<Arc<FlatHistoryStore>>,
    ) {
        system
            .state_history_context()
            .map_or((None, None, None, None), |(tip, ring, history)| {
                let (tip_root, tip_height) = tip.map_or((None, None), |(r, h)| (Some(r), Some(h)));
                (tip_root, tip_height, Some(ring.as_ref()), history)
            })
    }

    fn flat_history_fallback<'a>(
        tip_height: Option<u32>,
        history: &'a Option<Arc<FlatHistoryStore>>,
    ) -> Option<FlatHistoryFallback<'a>> {
        let (Some(tip_height), Some(store)) = (tip_height, history.as_deref()) else {
            return None;
        };
        Some(FlatHistoryFallback {
            store,
            tip_height,
            max_replay_blocks: DEFAULT_MAX_HISTORY_REPLAY_BLOCKS,
        })
    }

    /// Returns a base64 MPT proof for one storage key at one state root.
    ///
    /// Parameters: root hash (`UInt256`), script hash (`UInt160`), key (base64).
    pub fn get_proof(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Self::ensure_state_service(server)?;
        if params.len() != 3 {
            return Err(invalid_params(
                "getproof expects root hash, script hash and key",
            ));
        }
        let root_hash = Self::parse_root_hash(params, 0)?;
        let script_hash = Self::parse_script_hash(params, 1)?;
        let key = Self::parse_base64(params, 2, "Invalid key")?;
        let store = neo_storage::persistence::StoreCache::new_from_snapshot(
            server.system().store().snapshot(),
        );
        let system = server.system();
        let (tip_root, tip_height, undo_ring, history) = Self::history_args(&system);
        let fallback = Self::flat_history_fallback(tip_height, &history);
        let proof = build_state_proof(
            &store,
            root_hash,
            &script_hash,
            &key,
            tip_root,
            undo_ring,
            fallback,
        )
        .map_err(Self::proof_error)?;
        Ok(Value::String(Base64::encode(proof)))
    }

    /// Verifies a base64 MPT proof against a state root and returns the proven
    /// value as base64.
    ///
    /// Parameters: root hash (`UInt256`), proof (base64). Needs no store: the
    /// proof carries every node it relies on.
    pub fn verify_proof(_server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        if params.len() != 2 {
            return Err(invalid_params("verifyproof expects root hash and proof"));
        }
        let root_hash = Self::parse_root_hash(params, 0)?;
        let proof = Self::parse_base64(params, 1, "Invalid proof")?;
        let value = check_state_proof(root_hash, &proof).map_err(|err| match err {
            StateProofError::MalformedProof => invalid_params("Invalid proof"),
            other => Self::proof_error(other),
        })?;
        Ok(Value::String(Base64::encode(value)))
    }

    /// Returns one storage value at one state root as base64, without a proof.
    ///
    /// Parameters: root hash (`UInt256`), script hash (`UInt160`), key (base64).
    pub fn get_state(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Self::ensure_state_service(server)?;
        if params.len() != 3 {
            return Err(invalid_params(
                "getstate expects root hash, script hash and key",
            ));
        }
        let root_hash = Self::parse_root_hash(params, 0)?;
        let script_hash = Self::parse_script_hash(params, 1)?;
        let key = Self::parse_base64(params, 2, "Invalid key")?;
        let store = neo_storage::persistence::StoreCache::new_from_snapshot(
            server.system().store().snapshot(),
        );
        let system = server.system();
        let (tip_root, tip_height, undo_ring, history) = Self::history_args(&system);
        let fallback = Self::flat_history_fallback(tip_height, &history);
        let value = read_state_value(
            &store,
            root_hash,
            &script_hash,
            &key,
            tip_root,
            undo_ring,
            fallback,
        )
        .map_err(|err| match err {
            StateProofError::UnknownStorageItem => invalid_params("Unknown storage key"),
            other => Self::proof_error(other),
        })?;
        Ok(Value::String(Base64::encode(value)))
    }

    /// Scans storage entries matching a key prefix at one state root and returns
    /// base64 results plus MPT boundary proofs (`findstates`).
    ///
    /// Parameters: root hash (`UInt256`), script hash (`UInt160`), prefix (base64),
    /// optional `from` key (base64, default empty), optional `count` (integer,
    /// default [`MAX_FIND_STATES_RESULTS`]).
    pub fn find_states(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Self::ensure_state_service(server)?;
        if !(3..=5).contains(&params.len()) {
            return Err(invalid_params(
                "findstates expects root hash, script hash, prefix, and optional from/count",
            ));
        }
        let root_hash = Self::parse_root_hash(params, 0)?;
        let script_hash = Self::parse_script_hash(params, 1)?;
        let prefix = Self::parse_base64(params, 2, "Invalid prefix")?;
        let from = match params.get(3) {
            None | Some(Value::Null) => Vec::new(),
            Some(_) => Self::parse_base64(params, 3, "Invalid from key")?,
        };
        if !from.is_empty() && !from.starts_with(&prefix) {
            return Err(invalid_params("Invalid start key"));
        }
        let count = match params.get(4) {
            None | Some(Value::Null) => MAX_FIND_STATES_RESULTS,
            Some(value) => {
                let raw = value
                    .as_i64()
                    .ok_or_else(|| invalid_params("Invalid count parameter"))?;
                if raw <= 0 {
                    MAX_FIND_STATES_RESULTS
                } else {
                    usize::try_from(raw)
                        .unwrap_or(MAX_FIND_STATES_RESULTS)
                        .min(MAX_FIND_STATES_RESULTS)
                }
            }
        };

        let store = neo_storage::persistence::StoreCache::new_from_snapshot(
            server.system().store().snapshot(),
        );
        let system = server.system();
        let (tip_root, tip_height, undo_ring, history) = Self::history_args(&system);
        let fallback = Self::flat_history_fallback(tip_height, &history);
        let found = scan_state_values(
            &store,
            root_hash,
            &script_hash,
            &prefix,
            &from,
            count,
            tip_root,
            undo_ring,
            fallback,
        )
        .map_err(Self::proof_error)?;

        let results: Vec<Value> = found
            .results
            .into_iter()
            .map(|(k, v)| {
                json!({
                    "key": Base64::encode(k),
                    "value": Base64::encode(v),
                })
            })
            .collect();
        let mut obj = Map::new();
        obj.insert("results".to_string(), Value::Array(results));
        if let Some(first_proof) = found.first_proof {
            obj.insert(
                "firstProof".to_string(),
                Value::String(Base64::encode(first_proof)),
            );
        }
        if let Some(last_proof) = found.last_proof {
            obj.insert(
                "lastProof".to_string(),
                Value::String(Base64::encode(last_proof)),
            );
        }
        obj.insert("truncated".to_string(), Value::Bool(found.truncated));
        Ok(Value::Object(obj))
    }

    /// Proof-carrying storage lookup anchored to the latest validated (or local)
    /// state root, returning `{ rootIndex, rootHash, validated, value, proof }`.
    ///
    /// Parameters: script hash (`UInt160`), key (base64), optional `rootIndex` (`u32`).
    pub fn get_storage_with_proof(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let state_store = Self::ensure_state_service(server)?;
        if !(2..=3).contains(&params.len()) {
            return Err(invalid_params(
                "experimental_getstoragewithproof expects script hash, key, and optional root index",
            ));
        }
        let script_hash = Self::parse_script_hash(params, 0)?;
        let key = Self::parse_base64(params, 1, "Invalid key")?;
        let requested_index = match params.get(2) {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| invalid_params("Invalid root index"))?,
            ),
        };
        let target_index = requested_index
            .or_else(|| state_store.validated_root_index_opt())
            .or_else(|| state_store.local_root_index_opt())
            .ok_or_else(RpcError::unknown_state_root)?;
        let cache = server.system().store_cache();
        let (state_root, validated) =
            match read_validated_state_root_record(&cache, target_index).map_err(internal_error)? {
                Some(root) => (root, true),
                None => (
                    read_state_root_record(&cache, target_index)
                        .map_err(internal_error)?
                        .ok_or_else(RpcError::unknown_state_root)?,
                    false,
                ),
            };
        let system = server.system();
        let (tip_root, tip_height, undo_ring, history) = Self::history_args(&system);
        let fallback = Self::flat_history_fallback(tip_height, &history);
        let value = read_state_value(
            &cache,
            state_root.root_hash,
            &script_hash,
            &key,
            tip_root,
            undo_ring,
            fallback,
        )
        .map_err(Self::proof_error)?;
        let proof = build_state_proof(
            &cache,
            state_root.root_hash,
            &script_hash,
            &key,
            tip_root,
            undo_ring,
            fallback,
        )
        .map_err(Self::proof_error)?;
        Ok(json!({
            "rootIndex": state_root.index,
            "rootHash": state_root.root_hash.to_string(),
            "validated": validated,
            "value": Base64::encode(value),
            "proof": Base64::encode(proof),
        }))
    }

    /// Reads the string at `index`, reporting it with the C# StateService
    /// message when it is missing or not a string.
    fn param_text(params: &[Value], index: usize, label: &str) -> Result<String, RpcError> {
        let value = params.get(index).unwrap_or(&Value::Null);
        match value.as_str() {
            Some(text) => Ok(text.to_string()),
            None => Err(invalid_params(format!("{label}: {value}"))),
        }
    }

    fn parse_root_hash(params: &[Value], index: usize) -> Result<UInt256, RpcError> {
        let text = Self::param_text(params, index, "Invalid root hash")?;
        UInt256::from_str(text.trim())
            .map_err(|_| invalid_params(format!("Invalid root hash: {text}")))
    }

    fn parse_script_hash(params: &[Value], index: usize) -> Result<UInt160, RpcError> {
        let text = Self::param_text(params, index, "Invalid script hash")?;
        UInt160::from_str(text.trim())
            .map_err(|_| invalid_params(format!("Invalid script hash: {text}")))
    }

    fn parse_base64(params: &[Value], index: usize, label: &str) -> Result<Vec<u8>, RpcError> {
        let text = Self::param_text(params, index, label)?;
        decode_trimmed_base64_text(&text, format!("{label}: {text}"))
    }

    /// Maps a proof failure to the StateService RPC error with the same meaning.
    fn proof_error(error: StateProofError) -> RpcError {
        match error {
            StateProofError::UnknownStateRoot => RpcError::unknown_state_root(),
            StateProofError::UnknownContract => RpcError::unknown_contract(),
            StateProofError::UnknownStorageItem => RpcError::unknown_storage_item(),
            StateProofError::InvalidKey => invalid_params("Invalid key"),
            StateProofError::MalformedProof => RpcError::invalid_proof(),
            StateProofError::InvalidProof => RpcError::invalid_proof(),
            StateProofError::Storage(detail) => internal_error(detail),
            _ => internal_error("unknown state proof error"),
        }
    }

    /// Returns the state root at one block height, as `getstateroot`.
    ///
    /// The root the validators signed when the node has accepted one for that
    /// height (what light clients check), otherwise the root this node computed,
    /// without a witness.
    pub fn get_state_root(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Self::ensure_state_service(server)?;
        if params.len() != 1 {
            return Err(invalid_params("getstateroot expects exactly one index"));
        }
        let index = params[0]
            .as_u64()
            .or_else(|| params[0].as_str().and_then(|text| text.parse::<u64>().ok()))
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| invalid_params("index parameter required (block height)"))?;

        let cache = server.system().store_cache();
        let state_root =
            match read_validated_state_root_record(&cache, index).map_err(internal_error)? {
                Some(root) => Some(root),
                None => read_state_root_record(&cache, index).map_err(internal_error)?,
            }
            .ok_or_else(RpcError::unknown_state_root)?;
        Ok(Self::state_root_to_json(&state_root))
    }

    /// Returns independent local and quorum-validated state-root heights.
    pub fn get_state_height(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        if !params.is_empty() {
            return Err(invalid_params("getstateheight expects no parameters"));
        }
        let state_store = Self::ensure_state_service(server)?;
        Ok(json!({
            "localrootindex": state_store.local_root_index_opt(),
            "validatedrootindex": state_store.validated_root_index_opt(),
        }))
    }

    fn ensure_state_service(
        server: &RpcServer,
    ) -> Result<Arc<dyn neo_system::state_service::StateStoreService>, RpcError> {
        server
            .system()
            .state_store_typed()
            .map_err(internal_error)?
            .ok_or_else(|| RpcError::method_not_found().with_data("State service not available"))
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
                json!([{
                    "invocation": Base64::encode(witness.invocation_script()),
                    "verification": Base64::encode(witness.verification_script()),
                }])
            },
        );
        object.insert("witnesses".to_string(), witnesses);
        Value::Object(object)
    }
}

#[cfg(test)]
mod tests;
