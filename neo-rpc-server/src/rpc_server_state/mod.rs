//! State Service RPC endpoints backed by the canonical `neo-state-service` store.
//!
//! `getstateroot` / `getstateheight` expose the persisted roots; `getproof`,
//! `verifyproof`, `getstate` and `findstates` serve and check MPT state proofs
//! in the C# StateService wire format, which is what light clients verify
//! against a header's state root. `getunclaimedgas` lives in smart-contract RPCs.

use neo_cryptography::Base64;
use neo_primitives::UInt256;
use neo_system::state_service::{
    DEFAULT_MAX_HISTORY_REPLAY_BLOCKS, FlatHistoryFallback, FlatHistoryStore, StateProofError,
    StateRoot,
    commit_handlers::{
        read_local_root_cursor_from_raw_reader, read_local_root_cursor_from_snapshot,
        read_state_root_from_raw_reader, read_state_root_from_snapshot, read_state_root_record,
        read_validated_state_root_record,
    },
    proofs::{
        MAX_FIND_STATES_RESULTS, find_states_with_history as scan_state_values,
        get_proof_with_history as build_state_proof,
        get_state_and_proof_with_history as read_state_value_and_proof,
        get_state_with_history as read_state_value, try_direct_get_proof_from_consistent_reader,
        try_direct_get_proof_from_snapshot, try_direct_get_state_from_consistent_reader,
        try_direct_get_state_from_snapshot, verify_proof_with as check_state_proof_with,
    },
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;

const MAX_VIEW_CACHED_STATE_ROOTS: usize = 64;

pub(crate) struct CachedStateRoots {
    view: (usize, u64),
    entries: HashMap<u32, Arc<[u8]>>,
    snapshot_tip: Option<Option<(UInt256, u32)>>,
}

use super::rpc_error::RpcError;
use super::rpc_helpers::{
    decode_read_base64, decode_read_bytes, internal_error, invalid_params, invalid_read_text,
    invalid_read_value, read_integer, required_read_hash, required_read_param, required_read_u32,
    required_read_uint160,
};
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
            let name = h.descriptor().name.as_str();
            let raw: Option<Arc<crate::rpc_server::RpcRawCallback>> = match name {
                "getstateheight" => Some(Arc::new(Self::get_state_height_raw)),
                "getstateroot" => Some(Arc::new(Self::get_state_root_raw)),
                "getproof" => Some(Arc::new(Self::get_proof_raw)),
                "getstate" => Some(Arc::new(Self::get_state_raw)),
                "verifyproof" => Some(Arc::new(Self::verify_proof_raw)),
                _ => None,
            };
            let inline_safe = matches!(name, "getstateheight" | "getstateroot" | "verifyproof");
            let mut h = h;
            if let Some(raw_cb) = raw {
                h = h.with_raw_callback(raw_cb);
            }
            if inline_safe {
                h = h.with_inline_safe();
            }
            h
        })
        .collect()
    }

    fn history_args<'a>(
        system: &'a neo_system::NeoSystem,
        snapshot: &neo_storage::persistence::StoreCache,
    ) -> (
        Option<UInt256>,
        Option<u32>,
        Option<&'a neo_system::state_service::StateUndoRing>,
        Option<Arc<FlatHistoryStore>>,
    ) {
        // Derive `(tip_root, tip_height)` from the caller's pinned snapshot so a
        // concurrent block commit cannot skew the tip pointer ahead of the
        // `[0xf1]` path trie stored inside `snapshot`.
        let snapshot_tip =
            neo_system::state_service::commit_handlers::read_local_root_cursor(snapshot)
                .ok()
                .flatten()
                .and_then(|height| {
                    read_state_root_record(snapshot, height)
                        .ok()
                        .flatten()
                        .map(|rec| (rec.root_hash, height))
                });
        system.state_history_context().map_or(
            (None, None, None, None),
            |(live_tip, ring, history)| {
                let (tip_root, tip_height) = snapshot_tip
                    .or(live_tip)
                    .map_or((None, None), |(r, h)| (Some(r), Some(h)));
                (tip_root, tip_height, Some(ring.as_ref()), history)
            },
        )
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
        let b64 = Self::get_proof_base64(server, params)?;
        Ok(Value::String(b64))
    }

    fn get_proof_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let b64 = Self::get_proof_base64(server, params)?;
        let mut out = Vec::with_capacity(b64.len() + 2);
        out.push(b'"');
        out.extend_from_slice(b64.as_bytes());
        out.push(b'"');
        Ok(out)
    }

    fn cached_raw_reader_tip(
        server: &RpcServer,
        reader: &dyn neo_storage::persistence::ConsistentRawReader,
    ) -> Option<(UInt256, u32)> {
        let view = reader.view_id();
        if let Some(view) = view
            && let Some(tip) = server.state_roots.try_read().and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|cached| cached.view == view)
                    .and_then(|cached| cached.snapshot_tip)
            })
        {
            return tip;
        }
        let tip = read_local_root_cursor_from_raw_reader(reader)
            .ok()
            .flatten()
            .and_then(|height| {
                read_state_root_from_raw_reader(reader, height)
                    .ok()
                    .flatten()
                    .map(|rec| (rec.root_hash, height))
            });
        if let Some(view) = view
            && let Some(mut guard) = server.state_roots.try_write()
        {
            let cache = if guard.as_ref().is_some_and(|existing| existing.view == view) {
                guard.as_mut().expect("verified Some")
            } else {
                guard.insert(CachedStateRoots {
                    view,
                    entries: HashMap::new(),
                    snapshot_tip: None,
                })
            };
            cache.snapshot_tip = Some(tip);
        }
        tip
    }

    fn cached_snapshot_tip(
        server: &RpcServer,
        snapshot: &dyn neo_storage::persistence::StoreSnapshot,
    ) -> Option<(UInt256, u32)> {
        let view = snapshot.pinned_rpc_view();
        if let Some(view) = view
            && let Some(tip) = server.state_roots.try_read().and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|cached| cached.view == view)
                    .and_then(|cached| cached.snapshot_tip)
            })
        {
            return tip;
        }
        let tip = read_local_root_cursor_from_snapshot(snapshot)
            .ok()
            .flatten()
            .and_then(|height| {
                read_state_root_from_snapshot(snapshot, height)
                    .ok()
                    .flatten()
                    .map(|rec| (rec.root_hash, height))
            });
        if let Some(view) = view
            && let Some(mut guard) = server.state_roots.try_write()
        {
            let cache = if guard.as_ref().is_some_and(|existing| existing.view == view) {
                guard.as_mut().expect("verified Some")
            } else {
                guard.insert(CachedStateRoots {
                    view,
                    entries: HashMap::new(),
                    snapshot_tip: None,
                })
            };
            cache.snapshot_tip = Some(tip);
        }
        tip
    }

    fn with_string_base64_stack<const N: usize, R>(
        params: &[Value],
        index: usize,
        name: &str,
        label: &str,
        f: impl FnOnce(&[u8]) -> Result<R, RpcError>,
    ) -> Result<R, RpcError> {
        let value = required_read_param(params, index, name)?;
        let owned_text;
        let text = match value {
            Value::String(s) => s.as_str(),
            other => {
                owned_text = neo_primitives::codec::json::to_csharp_json_string(other, false)
                    .map_err(|_| invalid_read_value(label, other))?;
                owned_text.as_str()
            }
        };
        if (text.len() / 4) * 3 <= N {
            let mut stack = [0u8; N];
            if let Ok(written) = Base64::try_decode_slice(text, &mut stack) {
                return f(&stack[..written]);
            }
        }
        let decoded = decode_read_base64(text).ok_or_else(|| invalid_read_text(label, text))?;
        f(&decoded)
    }

    fn get_proof_base64(server: &RpcServer, params: &[Value]) -> Result<String, RpcError> {
        Self::ensure_state_service_enabled(server)?;
        let root_hash = required_read_hash(params, 0, "rootHash")?;
        let script_hash = required_read_uint160(params, 1, "scriptHash")?;
        Self::with_string_base64_stack::<128, String>(params, 2, "key", "Invalid key", |key| {
            let system = server.system_ref();
            let mut direct_outcome: Option<Result<Option<Vec<u8>>, StateProofError>> = None;
            if system
                .store_ref()
                .with_consistent_raw_reader(&mut |raw_reader| {
                    let tip_root = Self::cached_raw_reader_tip(server, raw_reader).map(|(r, _)| r);
                    direct_outcome = Some(try_direct_get_proof_from_consistent_reader(
                        raw_reader,
                        root_hash,
                        &script_hash,
                        key,
                        tip_root,
                    ));
                })
                && let Some(res) = direct_outcome
                && let Some(proof) = res.map_err(Self::proof_error)?
            {
                return Ok(Base64::encode(proof));
            }
            let snapshot = system.store_ref().try_snapshot().map_err(internal_error)?;
            let snapshot_tip = Self::cached_snapshot_tip(server, snapshot.as_ref());
            if let Some(proof) = try_direct_get_proof_from_snapshot(
                snapshot.as_ref(),
                root_hash,
                &script_hash,
                key,
                snapshot_tip.map(|(r, _)| r),
            )
            .map_err(Self::proof_error)?
            {
                drop(snapshot);
                return Ok(Base64::encode(proof));
            }
            let (tip_root, tip_height, undo_ring, history) = system.state_history_context().map_or(
                (None, None, None, None),
                |(live_tip, ring, history)| {
                    let (tip_root, tip_height) = snapshot_tip
                        .or(live_tip)
                        .map_or((None, None), |(r, h)| (Some(r), Some(h)));
                    (tip_root, tip_height, Some(ring.as_ref()), history)
                },
            );
            let store = neo_storage::persistence::StoreCache::new_from_snapshot_with_config(
                snapshot,
                neo_storage::persistence::data_cache::DataCacheConfig {
                    enable_hot_key_cache: false,
                    track_reads_in_write_cache: false,
                    ..neo_storage::persistence::data_cache::DataCacheConfig::default()
                },
            );
            let fallback = Self::flat_history_fallback(tip_height, &history);
            let proof = build_state_proof(
                &store,
                root_hash,
                &script_hash,
                key,
                tip_root,
                undo_ring,
                fallback,
            )
            .map_err(Self::proof_error)?;
            drop(store);
            Ok(Base64::encode(proof))
        })
    }

    /// Verifies a base64 MPT proof against a state root and returns the proven
    /// value as base64.
    ///
    /// Parameters: root hash (`UInt256`), proof (base64). Needs no store: the
    /// proof carries every node it relies on.
    pub fn verify_proof(_server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let b64 = Self::verify_proof_base64(params)?;
        Ok(Value::String(b64))
    }

    fn verify_proof_raw(_server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let b64 = Self::verify_proof_base64(params)?;
        let mut out = Vec::with_capacity(b64.len() + 2);
        out.push(b'"');
        out.extend_from_slice(b64.as_bytes());
        out.push(b'"');
        Ok(out)
    }

    fn verify_proof_base64(params: &[Value]) -> Result<String, RpcError> {
        let root_hash = required_read_hash(params, 0, "rootHash")?;
        Self::with_string_base64_stack::<4096, String>(
            params,
            1,
            "proof",
            "Invalid proof",
            |proof| {
                check_state_proof_with(root_hash, proof, |val| Base64::encode(val)).map_err(|err| {
                    match err {
                        StateProofError::MalformedProof => invalid_params("Invalid proof"),
                        other => Self::proof_error(other),
                    }
                })
            },
        )
    }

    fn with_read_bytes_stack<const N: usize, R>(
        params: &[Value],
        index: usize,
        name: &str,
        f: impl FnOnce(&[u8]) -> Result<R, RpcError>,
    ) -> Result<R, RpcError> {
        let value = required_read_param(params, index, name)?;
        let text = value
            .as_str()
            .ok_or_else(|| invalid_read_value("Invalid base64-encoded bytes", value))?;
        if (text.len() / 4) * 3 <= N {
            let mut stack = [0u8; N];
            if let Ok(written) = Base64::try_decode_slice(text, &mut stack) {
                return f(&stack[..written]);
            }
        }
        let decoded = decode_read_base64(text)
            .ok_or_else(|| invalid_read_value("Invalid Base64-encoded bytes", value))?;
        f(&decoded)
    }

    fn state_value_error(err: StateProofError) -> RpcError {
        match err {
            StateProofError::UnknownStorageItem => invalid_params("Unknown storage key"),
            other => Self::proof_error(other),
        }
    }

    /// Returns one storage value at one state root as base64, without a proof.
    ///
    /// Parameters: root hash (`UInt256`), script hash (`UInt160`), key (base64).
    pub fn get_state(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let b64 = Self::get_state_base64(server, params)?;
        Ok(Value::String(b64))
    }

    fn get_state_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let b64 = Self::get_state_base64(server, params)?;
        let mut out = Vec::with_capacity(b64.len() + 2);
        out.push(b'"');
        out.extend_from_slice(b64.as_bytes());
        out.push(b'"');
        Ok(out)
    }

    fn get_state_base64(server: &RpcServer, params: &[Value]) -> Result<String, RpcError> {
        Self::ensure_state_service_enabled(server)?;
        let root_hash = required_read_hash(params, 0, "rootHash")?;
        let script_hash = required_read_uint160(params, 1, "scriptHash")?;
        Self::with_read_bytes_stack::<128, String>(params, 2, "key", |key| {
            let system = server.system_ref();
            let mut direct_outcome: Option<Result<Option<Vec<u8>>, StateProofError>> = None;
            if system
                .store_ref()
                .with_consistent_raw_reader(&mut |raw_reader| {
                    let tip_root = Self::cached_raw_reader_tip(server, raw_reader).map(|(r, _)| r);
                    direct_outcome = Some(try_direct_get_state_from_consistent_reader(
                        raw_reader,
                        root_hash,
                        &script_hash,
                        key,
                        tip_root,
                    ));
                })
                && let Some(res) = direct_outcome
                && let Some(value) = res.map_err(Self::state_value_error)?
            {
                return Ok(Base64::encode(value));
            }
            let snapshot = system.store_ref().try_snapshot().map_err(internal_error)?;
            let snapshot_tip = Self::cached_snapshot_tip(server, snapshot.as_ref());
            if let Some(value) = try_direct_get_state_from_snapshot(
                snapshot.as_ref(),
                root_hash,
                &script_hash,
                key,
                snapshot_tip.map(|(r, _)| r),
            )
            .map_err(Self::state_value_error)?
            {
                drop(snapshot);
                return Ok(Base64::encode(value));
            }
            let (tip_root, tip_height, undo_ring, history) = system.state_history_context().map_or(
                (None, None, None, None),
                |(live_tip, ring, history)| {
                    let (tip_root, tip_height) = snapshot_tip
                        .or(live_tip)
                        .map_or((None, None), |(r, h)| (Some(r), Some(h)));
                    (tip_root, tip_height, Some(ring.as_ref()), history)
                },
            );
            let store = neo_storage::persistence::StoreCache::new_from_snapshot_with_config(
                snapshot,
                neo_storage::persistence::data_cache::DataCacheConfig {
                    enable_hot_key_cache: false,
                    track_reads_in_write_cache: false,
                    ..neo_storage::persistence::data_cache::DataCacheConfig::default()
                },
            );
            let fallback = Self::flat_history_fallback(tip_height, &history);
            let value = read_state_value(
                &store,
                root_hash,
                &script_hash,
                key,
                tip_root,
                undo_ring,
                fallback,
            )
            .map_err(Self::state_value_error)?;
            drop(store);
            Ok(Base64::encode(value))
        })
    }

    /// Scans storage entries matching a key prefix at one state root and returns
    /// base64 results plus MPT boundary proofs (`findstates`).
    ///
    /// Parameters: root hash (`UInt256`), script hash (`UInt160`), prefix (base64),
    /// optional `from` key (base64, default empty), optional `count` (integer,
    /// default [`MAX_FIND_STATES_RESULTS`]).
    pub fn find_states(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Self::ensure_state_service(server)?;
        let root_hash = required_read_hash(params, 0, "rootHash")?;
        let script_hash = required_read_uint160(params, 1, "scriptHash")?;
        let prefix = decode_read_bytes(required_read_param(params, 2, "prefix")?)?;
        let from = match params.get(3) {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => decode_read_bytes(value)?,
        };
        let count = match params.get(4) {
            None | Some(Value::Null) => MAX_FIND_STATES_RESULTS,
            Some(value) => {
                let raw = read_integer(value, f64::from(i32::MIN)..=f64::from(i32::MAX))
                    .ok_or_else(|| invalid_read_value("Invalid System.Int32 value", value))?
                    as i32;
                if raw <= 0 {
                    MAX_FIND_STATES_RESULTS
                } else {
                    (raw as usize).min(MAX_FIND_STATES_RESULTS)
                }
            }
        };
        if !from.is_empty() && !from.starts_with(&prefix) {
            return Err(invalid_params("Invalid start key"));
        }

        let system = server.system();
        let store = system.try_read_snapshot().map_err(internal_error)?;
        let (tip_root, tip_height, undo_ring, history) = Self::history_args(&system, &store);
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
        drop(store);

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
        let script_hash = required_read_uint160(params, 0, "scriptHash")?;
        let key = Self::parse_string_base64(params, 1, "key", "Invalid key")?;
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
        let system = server.system();
        let cache = system.try_read_snapshot().map_err(internal_error)?;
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
        let (tip_root, tip_height, undo_ring, history) = Self::history_args(&system, &cache);
        let fallback = Self::flat_history_fallback(tip_height, &history);
        let (value, proof) = read_state_value_and_proof(
            &cache,
            state_root.root_hash,
            &script_hash,
            &key,
            tip_root,
            undo_ring,
            fallback,
        )
        .map_err(Self::proof_error)?;
        let value = value.ok_or_else(RpcError::unknown_storage_item)?;
        let proof = proof.ok_or_else(RpcError::unknown_storage_item)?;
        drop(cache);
        Ok(json!({
            "rootIndex": state_root.index,
            "rootHash": state_root.root_hash.to_string(),
            "validated": validated,
            "value": Base64::encode(value),
            "proof": Base64::encode(proof),
        }))
    }

    /// Binds a C# `string` parameter decoded with `Convert.FromBase64String`,
    /// keeping error details bounded by `MAX_ERROR_INPUT`.
    fn parse_string_base64(
        params: &[Value],
        index: usize,
        name: &str,
        label: &str,
    ) -> Result<Vec<u8>, RpcError> {
        let value = required_read_param(params, index, name)?;
        let owned;
        let text = match value {
            Value::String(s) => s.as_str(),
            other => {
                owned = neo_primitives::codec::json::to_csharp_json_string(other, false)
                    .map_err(|_| invalid_read_value(label, other))?;
                owned.as_str()
            }
        };
        decode_read_base64(text).ok_or_else(|| invalid_read_text(label, text))
    }

    /// Maps a proof failure to the StateService RPC error with the same meaning.
    fn proof_error(error: StateProofError) -> RpcError {
        match error {
            StateProofError::UnknownStateRoot => RpcError::unknown_state_root(),
            StateProofError::UnsupportedState => RpcError::unsupported_state(),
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
        let raw = Self::get_state_root_raw_arc(server, params)?;
        serde_json::from_slice(&raw).map_err(internal_error)
    }

    fn get_state_root_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(Self::get_state_root_raw_arc(server, params)?.to_vec())
    }

    fn get_state_root_raw_arc(server: &RpcServer, params: &[Value]) -> Result<Arc<[u8]>, RpcError> {
        Self::ensure_state_service_enabled(server)?;
        let index = required_read_u32(params, 0, "index")?;

        let mut direct_hit: Option<Result<Arc<[u8]>, RpcError>> = None;
        if server
            .system_ref()
            .store_ref()
            .with_consistent_raw_reader(&mut |raw_reader| {
                let view = raw_reader.view_id();
                if let Some(view) = view
                    && let Some(hit) = server.state_roots.try_read().and_then(|guard| {
                        guard
                            .as_ref()
                            .filter(|cached| cached.view == view)
                            .and_then(|cached| cached.entries.get(&index).cloned())
                    })
                {
                    direct_hit = Some(Ok(hit));
                    return;
                }
                let state_root = match read_state_root_from_raw_reader(raw_reader, index)
                    .map_err(internal_error)
                    .and_then(|opt| opt.ok_or_else(RpcError::unknown_state_root))
                {
                    Ok(root) => root,
                    Err(err) => {
                        direct_hit = Some(Err(err));
                        return;
                    }
                };
                let raw: Arc<[u8]> = Self::state_root_to_raw_json(&state_root).into();
                if let Some(view) = view
                    && let Some(mut guard) = server.state_roots.try_write()
                {
                    let cache = if guard.as_ref().is_some_and(|existing| existing.view == view) {
                        guard.as_mut().expect("verified Some")
                    } else {
                        guard.insert(CachedStateRoots {
                            view,
                            entries: HashMap::new(),
                            snapshot_tip: None,
                        })
                    };
                    if cache.entries.len() < MAX_VIEW_CACHED_STATE_ROOTS
                        || cache.entries.contains_key(&index)
                    {
                        cache.entries.insert(index, Arc::clone(&raw));
                    }
                }
                direct_hit = Some(Ok(raw));
            })
            && let Some(res) = direct_hit
        {
            return res;
        }

        let snapshot = server
            .system_ref()
            .store_ref()
            .try_snapshot()
            .map_err(internal_error)?;
        let view = snapshot.pinned_rpc_view();
        if let Some(view) = view
            && let Some(hit) = server.state_roots.try_read().and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|cached| cached.view == view)
                    .and_then(|cached| cached.entries.get(&index).cloned())
            })
        {
            drop(snapshot);
            return Ok(hit);
        }
        let state_root = read_state_root_from_snapshot(snapshot.as_ref(), index)
            .map_err(internal_error)?
            .ok_or_else(RpcError::unknown_state_root)?;
        drop(snapshot);
        let raw: Arc<[u8]> = Self::state_root_to_raw_json(&state_root).into();
        if let Some(view) = view
            && let Some(mut guard) = server.state_roots.try_write()
        {
            let cache = if guard.as_ref().is_some_and(|existing| existing.view == view) {
                guard.as_mut().expect("verified Some")
            } else {
                guard.insert(CachedStateRoots {
                    view,
                    entries: HashMap::new(),
                    snapshot_tip: None,
                })
            };
            if cache.entries.len() < MAX_VIEW_CACHED_STATE_ROOTS
                || cache.entries.contains_key(&index)
            {
                cache.entries.insert(index, Arc::clone(&raw));
            }
        }
        Ok(raw)
    }

    /// Returns independent local and quorum-validated state-root heights.
    pub fn get_state_height(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let state_store = Self::ensure_state_service(server)?;
        let (local, validated) = state_store.root_indices();
        Ok(json!({
            "localrootindex": local,
            "validatedrootindex": validated,
        }))
    }

    fn get_state_height_raw(server: &RpcServer, _params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let state_store = Self::ensure_state_service(server)?;
        let (local, validated) = state_store.root_indices();
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(b"{\"localrootindex\":");
        match local {
            Some(v) => {
                let _ = write!(out, "{v}");
            }
            None => out.extend_from_slice(b"null"),
        }
        out.extend_from_slice(b",\"validatedrootindex\":");
        match validated {
            Some(v) => {
                let _ = write!(out, "{v}");
            }
            None => out.extend_from_slice(b"null"),
        }
        out.push(b'}');
        Ok(out)
    }

    fn state_root_to_raw_json(state_root: &StateRoot) -> Vec<u8> {
        let mut out = Vec::with_capacity(140);
        let _ = write!(
            out,
            "{{\"version\":{},\"index\":{},\"roothash\":\"{}\",\"witnesses\":[",
            state_root.version, state_root.index, state_root.root_hash
        );
        if let Some(witness) = &state_root.witness {
            out.extend_from_slice(b"{\"invocation\":\"");
            out.extend_from_slice(Base64::encode(witness.invocation_script()).as_bytes());
            out.extend_from_slice(b"\",\"verification\":\"");
            out.extend_from_slice(Base64::encode(witness.verification_script()).as_bytes());
            out.extend_from_slice(b"\"}");
        }
        out.extend_from_slice(b"]}");
        out
    }

    #[inline]
    fn ensure_state_service_enabled(server: &RpcServer) -> Result<(), RpcError> {
        if server.system_ref().has_state_store() {
            Ok(())
        } else {
            Err(RpcError::method_not_found().with_data("State service not available"))
        }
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
}

#[cfg(test)]
mod tests;
