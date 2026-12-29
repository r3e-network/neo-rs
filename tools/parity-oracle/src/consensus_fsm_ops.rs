//! Deterministic `dBFT 2.0` dynamic FSM differential handler wrapping `neo-consensus`.

use crate::rpc_ops::build_blocks_from_req;
use crate::{DEFAULT_TIMESTAMP_MS, build_settings, open_oracle_system};
use neo_consensus::messages::{ChangeViewMessage, ConsensusPayload, PrepareRequestMessage};
use neo_consensus::{
    ConsensusEvent, ConsensusMessageType, ConsensusResult, ConsensusService, ConsensusSignContext,
    ConsensusSigner, ValidatorInfo,
};
use neo_cryptography::{Crypto, ECCurve, ECPoint, Secp256r1Crypto};
use neo_execution::{LedgerContract, NeoToken};
use neo_primitives::codec::MemoryReader;
use neo_primitives::{UInt160, UInt256};
use neo_system::ExecutionMode;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

struct TestKeySigner {
    script_hash: UInt160,
    priv_key: [u8; 32],
}

impl ConsensusSigner for TestKeySigner {
    fn can_sign(&self, script_hash: &UInt160) -> bool {
        *script_hash == self.script_hash
    }

    fn sign(
        &self,
        data: &[u8],
        script_hash: &UInt160,
        _context: &ConsensusSignContext,
    ) -> ConsensusResult<Vec<u8>> {
        if *script_hash != self.script_hash {
            return Err(neo_consensus::ConsensusError::NotValidator);
        }
        Secp256r1Crypto::sign(data, &self.priv_key)
            .map(|sig| sig.to_vec())
            .map_err(|e| neo_consensus::ConsensusError::state_error(e.to_string()))
    }
}

fn script_hash_from_pubkey(pubkey: &[u8]) -> UInt160 {
    let mut script = Vec::with_capacity(pubkey.len() + 6);
    script.push(0x0C);
    script.push(pubkey.len() as u8);
    script.extend_from_slice(pubkey);
    script.push(0x41);
    let syscall_hash = Crypto::sha256(b"System.Crypto.CheckSig");
    script.extend_from_slice(&syscall_hash[..4]);
    UInt160::from_bytes(&Crypto::hash160(&script)).expect("script hash")
}

pub(crate) fn handle_consensus_fsm(req: &Value, rt: &Runtime) -> Value {
    let hardfork = req
        .get("hardfork")
        .and_then(Value::as_str)
        .unwrap_or("huyao");
    let my_index = req.get("my_index").and_then(Value::as_u64).unwrap_or(0) as u8;
    let start_ts = req
        .get("start_timestamp")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMESTAMP_MS);

    let priv_keys: Vec<[u8; 32]> = match req.get("validator_privkeys_hex").and_then(Value::as_array)
    {
        Some(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let raw = match hex::decode(item.as_str().unwrap_or("")) {
                    Ok(b) if b.len() == 32 => b,
                    _ => return json!({ "harness_error": "invalid validator_privkeys_hex" }),
                };
                let mut key = [0u8; 32];
                key.copy_from_slice(&raw);
                out.push(key);
            }
            out
        }
        None => return json!({ "harness_error": "missing validator_privkeys_hex" }),
    };

    let (mut settings, _) = match build_settings(hardfork) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    let mut standby_points = Vec::with_capacity(priv_keys.len());
    let mut keys_by_hash = std::collections::HashMap::with_capacity(priv_keys.len());
    for key in &priv_keys {
        let pub_bytes = match Secp256r1Crypto::derive_public_key(key) {
            Ok(p) => p,
            Err(e) => return json!({ "harness_error": format!("derive pubkey: {e}") }),
        };
        let point = match ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &pub_bytes) {
            Ok(p) => p,
            Err(e) => return json!({ "harness_error": format!("bad ecpoint: {e}") }),
        };
        keys_by_hash.insert(script_hash_from_pubkey(point.as_bytes()), *key);
        standby_points.push(point);
    }
    settings.standby_committee = standby_points;
    settings.validators_count = priv_keys.len() as i32;

    let _guard = rt.enter();
    let (system, _tempdir) = match open_oracle_system(req, settings.clone(), None) {
        Ok(s) => s,
        Err(e) => return json!({ "harness_error": e }),
    };

    let genesis_hash = system.genesis_block().hash();
    let built_blocks = match build_blocks_from_req(req, genesis_hash, &settings) {
        Ok(b) => b,
        Err(e) => {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": e });
        }
    };
    for (pb, eb) in built_blocks {
        let h = pb.index();
        if let Err(e) = system.persist_block_with_execution_mode(eb, ExecutionMode::Auto) {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": format!("persist_block {h}: {e}") });
        }
    }

    let snap = system.store_cache();
    let ledger = LedgerContract::new();
    let current_height = ledger.current_index(&snap).unwrap_or(0);
    let prev_hash = ledger
        .current_hash(&snap)
        .unwrap_or_else(|_| UInt256::zero());
    let prev_timestamp = ledger
        .get_trimmed_block(&snap, &prev_hash)
        .ok()
        .flatten()
        .map_or(0, |tb| tb.header.timestamp());
    let next_validators = NeoToken::new()
        .get_next_block_validators_snapshot(&snap, settings.validators_count as usize, &settings)
        .unwrap_or_else(|_| settings.standby_validators());
    let next_consensus_val =
        neo_execution::native::NativeHelpers::get_bft_address(&next_validators);

    let validators: Vec<ValidatorInfo> = next_validators
        .iter()
        .enumerate()
        .map(|(idx, pt)| ValidatorInfo {
            index: idx as u8,
            public_key: pt.clone(),
            script_hash: script_hash_from_pubkey(pt.as_bytes()),
        })
        .collect();
    let idx = usize::from(my_index);
    let Some(my_validator) = validators.get(idx) else {
        let _ = rt.block_on(system.shutdown());
        return json!({
            "harness_error": format!("my_index {my_index} out of bounds for {} validators", validators.len())
        });
    };
    let Some(&my_priv_key) = keys_by_hash.get(&my_validator.script_hash) else {
        let _ = rt.block_on(system.shutdown());
        return json!({
            "harness_error": format!("no private key matching validator {}", my_validator.script_hash)
        });
    };
    let my_script_hash = my_validator.script_hash;

    let clock_ms = Arc::new(AtomicU64::new(start_ts));
    let clock_ref = Arc::clone(&clock_ms);
    let (tx, mut rx) = mpsc::channel(256);
    let mut service =
        ConsensusService::new(settings.network, validators, Some(my_index), Vec::new(), tx);
    service.set_signer(Some(Arc::new(TestKeySigner {
        script_hash: my_script_hash,
        priv_key: my_priv_key,
    })));
    service.set_clock(Some(Arc::new(move || clock_ref.load(Ordering::Relaxed))));
    service.set_nonce_source(Some(Arc::new(|| 0u64)));
    service.set_expected_block_time(u64::from(settings.milliseconds_per_block));
    service.set_max_transactions_per_block(settings.max_transactions_per_block as usize);
    if let Err(e) = service.start(current_height + 1, start_ts, prev_hash, 0) {
        let _ = rt.block_on(system.shutdown());
        return json!({ "harness_error": format!("consensus start: {e}") });
    }
    service.set_prev_timestamp(prev_timestamp);
    service.set_next_consensus(next_consensus_val);
    // Drain any startup events before stepping.
    while rx.try_recv().is_ok() {}

    let mut step_results = Vec::new();

    if let Some(steps) = req.get("steps").and_then(Value::as_array) {
        for step in steps {
            let action = step.get("action").and_then(Value::as_str).unwrap_or("");
            let mut emitted_types = Vec::new();
            let mut emitted_cvs = Vec::new();
            let mut step_committed = false;

            match action {
                "set_time" => {
                    let ts = step
                        .get("timestamp")
                        .and_then(Value::as_u64)
                        .unwrap_or(start_ts);
                    clock_ms.store(ts, Ordering::Relaxed);
                }
                "timer" => {
                    let ts = step
                        .get("timestamp")
                        .and_then(Value::as_u64)
                        .unwrap_or(start_ts);
                    let deadline = service
                        .context()
                        .view_start_time
                        .saturating_add(service.context().get_timeout());
                    // C# `OnTimer` and Go `OnTimeout` fire the active round timer
                    // directly without checking wall-clock drift against backoff.
                    let effective_ts = ts.max(deadline.saturating_add(1));
                    clock_ms.store(effective_ts, Ordering::Relaxed);
                    let _ = service.on_timer_tick(effective_ts);
                }
                "message" => {
                    let payload_hex = step
                        .get("payload_hex")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let raw = match hex::decode(payload_hex) {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = rt.block_on(system.shutdown());
                            return json!({ "harness_error": format!("bad payload_hex: {e}") });
                        }
                    };
                    let mut reader = MemoryReader::new(&raw);
                    let parsed = (|| -> Result<(Vec<u8>, Vec<u8>), String> {
                        let _category = reader.read_var_bytes(32).map_err(|e| e.to_string())?;
                        let _valid_start = reader.read_u32().map_err(|e| e.to_string())?;
                        let _valid_end = reader.read_u32().map_err(|e| e.to_string())?;
                        let _sender = reader.read_bytes(20).map_err(|e| e.to_string())?;
                        let data = reader
                            .read_var_bytes(u16::MAX as usize)
                            .map_err(|e| e.to_string())?;
                        let _witness_cnt = reader.read_u8().map_err(|e| e.to_string())?;
                        let inv_script = reader.read_var_bytes(1024).map_err(|e| e.to_string())?;
                        let _ver_script = reader.read_var_bytes(1024).map_err(|e| e.to_string())?;
                        Ok((data, inv_script))
                    })();
                    let (ext_data, inv_script) = match parsed {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = rt.block_on(system.shutdown());
                            return json!({ "harness_error": format!("ext deserialize: {e}") });
                        }
                    };
                    let inv = neo_protocol::contract_scripts::parse_single_signature_invocation(
                        &inv_script,
                    )
                    .map(<[u8]>::to_vec)
                    .unwrap_or(inv_script);
                    let cp = match ConsensusPayload::from_message_bytes(
                        settings.network,
                        &ext_data,
                        inv,
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = rt.block_on(system.shutdown());
                            return json!({ "harness_error": format!("cp decode: {e}") });
                        }
                    };
                    let maybe_prep = if cp.message_type == ConsensusMessageType::PrepareRequest {
                        PrepareRequestMessage::deserialize_body(
                            &cp.data,
                            cp.block_index,
                            cp.view_number,
                            cp.validator_index,
                        )
                        .ok()
                    } else {
                        None
                    };
                    let _ = service.process_message(cp);
                    if let Some(prep) = maybe_prep
                        && prep.transaction_hashes.is_empty()
                    {
                        let _ = service.on_transactions_received(Vec::new());
                    }
                }
                "snapshot" => {}
                other => {
                    let _ = rt.block_on(system.shutdown());
                    return json!({ "harness_error": format!("unknown consensus_fsm action: {other}") });
                }
            }

            while let Ok(ev) = rx.try_recv() {
                match ev {
                    ConsensusEvent::BroadcastMessage(payload) => {
                        let name = match payload.message_type {
                            ConsensusMessageType::ChangeView => "ChangeView",
                            ConsensusMessageType::PrepareRequest => "PrepareRequest",
                            ConsensusMessageType::PrepareResponse => "PrepareResponse",
                            ConsensusMessageType::Commit => "Commit",
                            ConsensusMessageType::RecoveryRequest => "RecoveryRequest",
                            ConsensusMessageType::RecoveryMessage => "RecoveryMessage",
                        };
                        emitted_types.push(name);
                        if payload.message_type == ConsensusMessageType::ChangeView
                            && let Ok(cv) = ChangeViewMessage::deserialize(
                                &payload.data,
                                payload.block_index,
                                payload.view_number,
                                payload.validator_index,
                            )
                            && let Ok(nv) = cv.new_view_number()
                        {
                            emitted_cvs.push(json!({
                                "new_view_number": nv,
                                "reason": format!("{:?}", cv.reason),
                            }));
                        }
                    }
                    ConsensusEvent::BlockCommitted { .. } => {
                        step_committed = true;
                    }
                    ConsensusEvent::RequestTransactions { .. } => {
                        let _ = service.on_transactions_received(Vec::new());
                    }
                    ConsensusEvent::ViewChanged { .. } => {}
                }
            }

            let ctx = service.context();
            let mut response_count = ctx.prepare_responses.len();
            if ctx.prepare_request_received {
                response_count += 1;
            }
            let view_changing = ctx
                .my_index
                .and_then(|idx| ctx.change_views.get(&idx))
                .is_some_and(|(new_view, _)| *new_view > ctx.view_number);
            step_results.push(json!({
                "block_index": ctx.block_index,
                "view_number": ctx.view_number,
                "primary_index": ctx.primary_index(),
                "validator_count": ctx.validators.len(),
                "next_consensus": ctx.next_consensus_address().to_string(),
                "request_received": ctx.prepare_request_received,
                "response_count": response_count,
                "commit_count": ctx.count_committed(),
                "view_changing": view_changing,
                "block_committed": step_committed,
                "emitted_types": emitted_types,
                "emitted_change_views": emitted_cvs,
            }));
        }
    }

    if let Err(e) = rt.block_on(system.shutdown()) {
        return json!({ "harness_error": format!("NeoSystem shutdown: {e}") });
    }
    json!({ "steps": step_results })
}
