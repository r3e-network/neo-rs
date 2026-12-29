//! Protected RPC handlers exposing the AI-Agent [`PolicyVault`].
//!
//! Pairs with read-only `experimental_agentsimulatetransaction`: agents first
//! obtain a deterministic `simulationTicket`, then evaluate spending requests
//! through these protected endpoints without exposing raw private keys or
//! adding mutating tools to the read-only `/mcp` endpoint.

use std::collections::BTreeSet;

use neo_keystore::signing::{PasskeyApproval, SessionPolicy, VaultDecision, VaultRequest};
use serde_json::{Value, json};

use super::RpcServerWallet;
use crate::rpc_error::RpcError;
use crate::rpc_helpers::{expect_string_param, invalid_params};
use crate::rpc_server::RpcServer;

const MAX_SESSION_ID_LEN: usize = 128;
const MAX_ALLOWED_CONTRACTS: usize = 256;
const MAX_AUDIT_PAGE: usize = 500;

fn parse_fixed_hex<const N: usize>(raw: &str, label: &str) -> Result<[u8; N], RpcError> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    let bytes = neo_cryptography::Hex::decode(stripped)
        .map_err(|_| invalid_params(format!("invalid hex encoding for {label}")))?;
    bytes
        .try_into()
        .map_err(|_| invalid_params(format!("{label} must be exactly {N} bytes")))
}

fn parse_u64_field(obj: &serde_json::Map<String, Value>, key: &str) -> Result<u64, RpcError> {
    let value = obj
        .get(key)
        .ok_or_else(|| invalid_params(format!("missing required field '{key}'")))?;
    if let Some(n) = value.as_u64() {
        return Ok(n);
    }
    if let Some(s) = value.as_str() {
        return s
            .trim()
            .parse::<u64>()
            .map_err(|_| invalid_params(format!("field '{key}' must be an unsigned integer")));
    }
    Err(invalid_params(format!(
        "field '{key}' must be an unsigned integer"
    )))
}

fn parse_i64_field(obj: &serde_json::Map<String, Value>, key: &str) -> Result<i64, RpcError> {
    let value = obj
        .get(key)
        .ok_or_else(|| invalid_params(format!("missing required field '{key}'")))?;
    if let Some(n) = value.as_i64() {
        return Ok(n);
    }
    if let Some(s) = value.as_str() {
        return s
            .trim()
            .parse::<i64>()
            .map_err(|_| invalid_params(format!("field '{key}' must be a signed integer")));
    }
    Err(invalid_params(format!(
        "field '{key}' must be a signed integer"
    )))
}

fn parse_session_id(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SESSION_ID_LEN {
        return Err(invalid_params(format!(
            "sessionId must be 1..={MAX_SESSION_ID_LEN} bytes"
        )));
    }
    Ok(trimmed.to_string())
}

impl RpcServerWallet {
    /// Registers or updates an AI-Agent session policy in the server's [`PolicyVault`].
    pub(super) fn agent_policy_register(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        let obj = params
            .first()
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_params("expected policy object as first parameter"))?;
        let session_id = parse_session_id(
            obj.get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_params("missing required field 'sessionId'"))?,
        )?;
        let expires_at_ms = parse_i64_field(obj, "expiresAtMs")?;
        let max_fee_per_tx_datoshi = parse_u64_field(obj, "maxFeePerTxDatoshi")?;
        let max_spend_per_tx_datoshi = parse_u64_field(obj, "maxSpendPerTxDatoshi")?;
        let max_spend_per_window_datoshi = parse_u64_field(obj, "maxSpendPerWindowDatoshi")?;
        let window_ms = parse_i64_field(obj, "windowMs")?;
        if window_ms < 0 {
            return Err(invalid_params("field 'windowMs' must be non-negative"));
        }
        let require_simulation_ticket = obj
            .get("requireSimulationTicket")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let mut allowed_contracts = BTreeSet::new();
        if let Some(arr) = obj.get("allowedContracts") {
            let items = arr
                .as_array()
                .ok_or_else(|| invalid_params("field 'allowedContracts' must be an array"))?;
            if items.len() > MAX_ALLOWED_CONTRACTS {
                return Err(invalid_params(format!(
                    "field 'allowedContracts' exceeds limit of {MAX_ALLOWED_CONTRACTS}"
                )));
            }
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| invalid_params("allowedContracts entries must be strings"))?;
                allowed_contracts.insert(Self::parse_script_hash(server, s)?);
            }
        }

        let approver_pubkey = match obj.get("approverPubkey") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let raw = v
                    .as_str()
                    .ok_or_else(|| invalid_params("field 'approverPubkey' must be a hex string"))?;
                let stripped = raw
                    .trim()
                    .strip_prefix("0x")
                    .or_else(|| raw.trim().strip_prefix("0X"))
                    .unwrap_or(raw.trim());
                let bytes = neo_cryptography::Hex::decode(stripped)
                    .map_err(|_| invalid_params("invalid hex encoding for approverPubkey"))?;
                if bytes.len() != 33 && bytes.len() != 65 {
                    return Err(invalid_params(
                        "approverPubkey must be a 33-byte compressed or 65-byte uncompressed P-256 key",
                    ));
                }
                Some(bytes)
            }
        };

        server.policy_vault().register_session(SessionPolicy {
            session_id: session_id.clone(),
            expires_at_ms,
            max_fee_per_tx_datoshi,
            max_spend_per_tx_datoshi,
            max_spend_per_window_datoshi,
            window_ms,
            allowed_contracts,
            require_simulation_ticket,
            approver_pubkey,
        });

        Ok(json!({
            "registered": true,
            "sessionId": session_id,
        }))
    }

    /// Revokes an AI-Agent session key immediately.
    pub(super) fn agent_policy_revoke(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        let session_id = parse_session_id(&expect_string_param(
            params,
            0,
            "experimental_agentpolicyrevoke",
        )?)?;
        let revoked = server.policy_vault().revoke_session(&session_id);
        Ok(json!({
            "sessionId": session_id,
            "revoked": revoked,
        }))
    }

    /// Evaluates a proposed AI-Agent action against the server's [`PolicyVault`].
    pub(super) fn agent_policy_evaluate(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        let obj = params.first().and_then(Value::as_object).ok_or_else(|| {
            invalid_params("expected evaluation request object as first parameter")
        })?;
        let session_id = parse_session_id(
            obj.get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_params("missing required field 'sessionId'"))?,
        )?;
        let script_hash_str = obj
            .get("scriptHash")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_params("missing required field 'scriptHash'"))?;
        let script_hash = Self::parse_script_hash(server, script_hash_str)?;
        let fee_datoshi = parse_u64_field(obj, "feeDatoshi")?;
        let spend_datoshi = parse_u64_field(obj, "spendDatoshi")?;
        if obj.get("nowMs").is_some_and(|v| !v.is_null()) {
            return Err(invalid_params(
                "caller-supplied 'nowMs' is forbidden; server clock is authoritative",
            ));
        }
        let now_ms = server.policy_vault_now_ms();
        let simulation_ticket = match obj.get("simulationTicket") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = v.as_str().ok_or_else(|| {
                    invalid_params("field 'simulationTicket' must be a 32-byte hex string")
                })?;
                Some(parse_fixed_hex::<32>(s, "simulationTicket")?)
            }
        };
        let human_approval = match obj.get("humanApproval") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let approval_obj = v
                    .as_object()
                    .ok_or_else(|| invalid_params("field 'humanApproval' must be an object"))?;
                let sig_str = approval_obj
                    .get("signature")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_params("missing 'humanApproval.signature'"))?;
                let signature = parse_fixed_hex::<64>(sig_str, "humanApproval.signature")?;
                let expires_at_ms = parse_i64_field(approval_obj, "expiresAtMs")?;
                Some(PasskeyApproval {
                    signature,
                    expires_at_ms,
                })
            }
        };

        let (signers, _) = crate::smart_contract::helpers::parse_signers_and_witnesses(
            server,
            obj.get("signers"),
        )?;
        let signers_digest = signers
            .as_deref()
            .filter(|list| !list.is_empty())
            .map(crate::smart_contract::helpers::canonical_signers_digest);
        let decision = server.policy_vault().evaluate(&VaultRequest {
            session_id,
            script_hash,
            fee_datoshi,
            spend_datoshi,
            simulation_ticket,
            signers_digest,
            now_ms,
            human_approval,
        });

        Ok(match decision {
            VaultDecision::Approved => json!({
                "decision": "approved",
                "approved": true,
            }),
            VaultDecision::Denied { reason } => json!({
                "decision": "denied",
                "approved": false,
                "reason": reason,
            }),
            VaultDecision::RequireHumanApproval {
                challenge_digest,
                challenge_expires_at_ms,
                reason,
            } => json!({
                "decision": "require_human_approval",
                "approved": false,
                "reason": reason,
                "challengeDigest": neo_cryptography::Hex::encode(challenge_digest),
                "challengeExpiresAtMs": challenge_expires_at_ms,
            }),
        })
    }

    /// Returns a bounded slice of the hash-chained [`PolicyVault`] audit ledger
    /// along with full-chain integrity verification status.
    pub(super) fn agent_policy_audit(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        let offset = params.first().and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = params
            .get(1)
            .and_then(Value::as_u64)
            .map_or(MAX_AUDIT_PAGE, |n| (n as usize).min(MAX_AUDIT_PAGE));
        let records = server.policy_vault().audit_log();
        let chain_valid = neo_keystore::signing::verify_audit_records(&records);
        let total = records.len();
        let entries: Vec<Value> = records
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|r| {
                json!({
                    "seq": r.seq,
                    "prevHash": neo_cryptography::Hex::encode(r.prev_hash),
                    "entryHash": neo_cryptography::Hex::encode(r.entry_hash),
                    "sessionId": r.session_id,
                    "scriptHash": r.script_hash.to_string(),
                    "feeDatoshi": r.fee_datoshi,
                    "spendDatoshi": r.spend_datoshi,
                    "simulationTicket": r.simulation_ticket.map(neo_cryptography::Hex::encode),
                    "signersDigest": r.signers_digest.map(neo_cryptography::Hex::encode),
                    "decision": r.decision,
                    "reason": r.reason,
                    "timestampMs": r.timestamp_ms,
                })
            })
            .collect();
        Ok(json!({
            "chainValid": chain_valid,
            "total": total,
            "offset": offset,
            "entries": entries,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RpcServerSmartContract;
    use crate::test_support::test_system;
    use base64::Engine as _;
    use neo_keystore::signing::build_approval_challenge;
    use neo_vm::OpCode;
    use neo_wallets::KeyPair;
    use std::sync::Arc;

    fn call(server: &RpcServer, method: &str, params: Value) -> Value {
        let handler = server
            .handlers_guard()
            .get(method)
            .cloned()
            .unwrap_or_else(|| panic!("handler '{method}' must be registered"));
        let slice = params.as_array().map_or(&[][..], Vec::as_slice);
        (handler.callback())(server, slice).unwrap_or_else(|e| panic!("{method} failed: {e:?}"))
    }

    #[tokio::test]
    async fn simulate_ticket_flows_through_policy_vault_rpc_with_passkey_and_audit_chain() {
        let system = test_system();
        let config = crate::RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        };
        let mut server = RpcServer::new(system, config);
        server.register_handlers(RpcServerSmartContract::register_handlers());
        server.register_handlers(RpcServerWallet::register_handlers());

        // Confirm all policy endpoints are registered as protected.
        for name in [
            "experimental_agentpolicyregister",
            "experimental_agentpolicyrevoke",
            "experimental_agentpolicyevaluate",
            "experimental_agentpolicyaudit",
        ] {
            let handler = server
                .handlers_guard()
                .get(name)
                .cloned()
                .expect("handler registered");
            assert!(
                handler.descriptor().requires_auth,
                "{name} must require auth"
            );
        }

        // 1. Produce a real simulationTicket via read-only agent simulation.
        let signer_a = json!([{
            "account": neo_primitives::UInt160::from([0x11; 20]).to_string(),
            "scopes": "CalledByEntry",
        }]);
        let signer_b = json!([{
            "account": neo_primitives::UInt160::from([0x22; 20]).to_string(),
            "scopes": "CalledByEntry",
        }]);
        let script = [OpCode::PUSH1 as u8, OpCode::RET as u8];
        let sim = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([
                base64::engine::general_purpose::STANDARD.encode(script),
                signer_a
            ]),
        );
        assert_eq!(sim["approved"], true);
        let ticket_hex = sim["simulationTicket"].as_str().expect("simulationTicket");
        let sim_hash = sim["summary"]["scriptHash"].as_str().expect("scriptHash");
        let sim_fee: u64 = sim["summary"]["gasConsumed"]
            .as_str()
            .expect("gasConsumed")
            .parse()
            .expect("u64 fee");

        // 2. Register an AI-Agent session policy with a P-256 Passkey approver.
        let approver = KeyPair::generate().expect("p256 keypair");
        let reg = call(
            &server,
            "experimental_agentpolicyregister",
            json!([{
                "sessionId": "ai-ops-1",
                "expiresAtMs": 100_000,
                "maxFeePerTxDatoshi": sim_fee.saturating_add(100),
                "maxSpendPerTxDatoshi": 500,
                "maxSpendPerWindowDatoshi": 700,
                "windowMs": 5_000,
                "allowedContracts": [sim_hash],
                "requireSimulationTicket": true,
                "approverPubkey": neo_cryptography::Hex::encode(approver.compressed_public_key()),
            }]),
        );
        assert_eq!(reg["registered"], true);

        // 2b. Caller-supplied nowMs must be rejected unconditionally.
        let handler = server
            .handlers_guard()
            .get("experimental_agentpolicyevaluate")
            .cloned()
            .expect("evaluate handler");
        let now_ms_err = (handler.callback())(
            &server,
            &[json!({
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 1,
                "nowMs": 0,
            })],
        );
        assert!(
            now_ms_err.is_err(),
            "caller-supplied nowMs must be rejected"
        );

        // 3. Missing ticket is denied unconditionally.
        server.set_policy_vault_now_ms_for_test(1_000);
        let denied = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 100,
            }]),
        );
        assert_eq!(denied["decision"], "denied");

        // 4. Real ticket within caps is approved.
        server.set_policy_vault_now_ms_for_test(1_100);
        let approved = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 400,
                "simulationTicket": ticket_hex,
                "signers": signer_b,
            }]),
        );
        assert_eq!(approved["decision"], "denied");

        let no_signer_eval = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 400,
                "simulationTicket": ticket_hex,
            }]),
        );
        assert_eq!(no_signer_eval["decision"], "denied");

        let approved = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 400,
                "simulationTicket": ticket_hex,
                "signers": signer_a,
            }]),
        );
        assert_eq!(approved["decision"], "approved");
        assert_eq!(approved["approved"], true);

        let escalated_sim = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([
                base64::engine::general_purpose::STANDARD.encode(script),
                signer_a
            ]),
        );
        let escalated_ticket = escalated_sim["simulationTicket"]
            .as_str()
            .expect("escalated simulationTicket");

        // 5. Over rolling window escalates with exact challengeExpiresAtMs & digest.
        server.set_policy_vault_now_ms_for_test(1_200);
        let escalated = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 400,
                "simulationTicket": escalated_ticket,
                "signers": signer_a,
            }]),
        );
        assert_eq!(escalated["decision"], "require_human_approval");
        let exp = escalated["challengeExpiresAtMs"]
            .as_i64()
            .expect("challengeExpiresAtMs");
        let expected_digest = escalated["challengeDigest"]
            .as_str()
            .expect("challengeDigest");
        let hash_val = RpcServerWallet::parse_script_hash(&server, sim_hash).expect("hash");
        let ticket_bytes = parse_fixed_hex::<32>(escalated_ticket, "ticket").expect("ticket");
        let (parsed_a, _) =
            crate::smart_contract::helpers::parse_signers_and_witnesses(&server, Some(&signer_a))
                .expect("parse signer_a");
        let signer_a_digest = crate::smart_contract::helpers::canonical_signers_digest(
            parsed_a.as_deref().expect("non-empty signer_a"),
        );
        let challenge = build_approval_challenge(
            "ai-ops-1",
            &hash_val,
            sim_fee,
            400,
            Some(&ticket_bytes),
            Some(&signer_a_digest),
            exp,
        );
        assert_eq!(
            neo_cryptography::Hex::encode(neo_cryptography::Crypto::sha256(&challenge)),
            expected_digest
        );

        // 6. Sign the exact challenge with the P-256 Passkey -> approved ONCE.
        server.set_policy_vault_now_ms_for_test(1_250);
        let sig = approver.sign(&challenge).expect("sign challenge");
        let sig_hex = neo_cryptography::Hex::encode(&sig);
        let escalated_ok = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 400,
                "simulationTicket": escalated_ticket,
                "signers": signer_a,
                "humanApproval": {
                    "signature": sig_hex,
                    "expiresAtMs": exp,
                }
            }]),
        );
        assert_eq!(escalated_ok["decision"], "approved");

        // 7. Replay of the same approval is rejected.
        server.set_policy_vault_now_ms_for_test(1_251);
        let replay = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 400,
                "simulationTicket": escalated_ticket,
                "signers": signer_a,
                "humanApproval": {
                    "signature": sig_hex,
                    "expiresAtMs": exp,
                }
            }]),
        );
        assert_eq!(replay["decision"], "denied");

        // 8. Audit chain verifies intact across all 7 evaluations.
        let audit = call(&server, "experimental_agentpolicyaudit", json!([0, 50]));
        assert_eq!(audit["chainValid"], true);
        assert_eq!(audit["total"], 7);
        assert_eq!(audit["entries"].as_array().unwrap().len(), 7);

        // 9. Revocation immediately blocks future evaluations.
        let revoked = call(
            &server,
            "experimental_agentpolicyrevoke",
            json!(["ai-ops-1"]),
        );
        assert_eq!(revoked["revoked"], true);
        server.set_policy_vault_now_ms_for_test(1_300);
        let after_revoke = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "ai-ops-1",
                "scriptHash": sim_hash,
                "feeDatoshi": sim_fee,
                "spendDatoshi": 1,
                "simulationTicket": ticket_hex,
            }]),
        );
        assert_eq!(after_revoke["decision"], "denied");
    }

    #[tokio::test]
    async fn forged_mismatched_and_faulted_simulation_tickets_are_denied() {
        let system = test_system();
        let config = crate::RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        };
        let mut server = RpcServer::new(system, config);
        server.register_handlers(RpcServerSmartContract::register_handlers());
        server.register_handlers(RpcServerWallet::register_handlers());

        let signer = json!([{
            "account": neo_primitives::UInt160::from([0x11; 20]).to_string(),
            "scopes": "CalledByEntry",
        }]);
        let ok_script = [OpCode::PUSH1 as u8, OpCode::RET as u8];
        let ok_sim = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([
                base64::engine::general_purpose::STANDARD.encode(ok_script),
                signer
            ]),
        );
        assert_eq!(ok_sim["approved"], true);
        let ok_ticket = ok_sim["simulationTicket"].as_str().unwrap();
        let ok_hash = ok_sim["summary"]["scriptHash"].as_str().unwrap();
        let ok_fee: u64 = ok_sim["summary"]["gasConsumed"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        let fault_script = [OpCode::ABORT as u8];
        let fault_sim = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([
                base64::engine::general_purpose::STANDARD.encode(fault_script),
                signer
            ]),
        );
        assert_eq!(fault_sim["approved"], false);
        let fault_ticket = fault_sim["simulationTicket"].as_str().unwrap();
        let fault_hash = fault_sim["summary"]["scriptHash"].as_str().unwrap();

        let _ = call(
            &server,
            "experimental_agentpolicyregister",
            json!([{
                "sessionId": "ai-ops-2",
                "expiresAtMs": 100_000,
                "maxFeePerTxDatoshi": ok_fee.saturating_add(100),
                "maxSpendPerTxDatoshi": 500,
                "maxSpendPerWindowDatoshi": 700,
                "windowMs": 5_000,
                "allowedContracts": [ok_hash, fault_hash],
                "requireSimulationTicket": true,
            }]),
        );
        server.set_policy_vault_now_ms_for_test(1_000);

        let forged = neo_cryptography::Hex::encode([0x44u8; 32]);
        for (label, hash, fee, ticket) in [
            ("forged", ok_hash, ok_fee, forged.as_str()),
            ("mismatched_hash", fault_hash, ok_fee, ok_ticket),
            ("under_fee", ok_hash, ok_fee.saturating_sub(1), ok_ticket),
            ("faulted_sim", fault_hash, ok_fee, fault_ticket),
        ] {
            let res = call(
                &server,
                "experimental_agentpolicyevaluate",
                json!([{
                    "sessionId": "ai-ops-2",
                    "scriptHash": hash,
                    "feeDatoshi": fee,
                    "spendDatoshi": 1,
                    "simulationTicket": ticket,
                    "signers": signer,
                }]),
            );
            assert_eq!(res["decision"], "denied", "{label} must be denied");
        }
    }

    #[tokio::test]
    async fn single_use_ticket_session_binding_and_suppressed_mcp_preview() {
        let system = test_system();
        let config = crate::RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        };
        let mut server = RpcServer::new(system, config);
        server.register_handlers(RpcServerSmartContract::register_handlers());
        server.register_handlers(RpcServerWallet::register_handlers());

        // Protected metadata check on experimental_agentsimulatetransaction.
        let sc_handlers = RpcServerSmartContract::register_handlers();
        let sim_handler = sc_handlers
            .iter()
            .find(|h| h.descriptor().name == "experimental_agentsimulatetransaction")
            .expect("registered");
        assert!(sim_handler.descriptor().requires_auth());

        let signer = json!([{
            "account": neo_primitives::UInt160::from([0x11; 20]).to_string(),
            "scopes": "CalledByEntry",
        }]);
        let script = [OpCode::PUSH1 as u8, OpCode::RET as u8];
        let b64 = base64::engine::general_purpose::STANDARD.encode(script);
        let sim = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([b64, signer, { "sessionId": "sess-a" }]),
        );
        assert_eq!(sim["approved"], true);
        let ticket = sim["simulationTicket"].as_str().unwrap();
        let hash = sim["summary"]["scriptHash"].as_str().unwrap();
        let fee: u64 = sim["summary"]["gasConsumed"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        for sid in ["sess-a", "sess-b"] {
            let _ = call(
                &server,
                "experimental_agentpolicyregister",
                json!([{
                    "sessionId": sid,
                    "expiresAtMs": 100_000,
                    "maxFeePerTxDatoshi": fee.saturating_add(100),
                    "maxSpendPerTxDatoshi": 500,
                    "maxSpendPerWindowDatoshi": 1000,
                    "windowMs": 5_000,
                    "allowedContracts": [hash],
                    "requireSimulationTicket": true,
                }]),
            );
        }
        server.set_policy_vault_now_ms_for_test(1_000);
        // Cross-session reuse denied.
        let wrong_sess = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "sess-b",
                "scriptHash": hash,
                "feeDatoshi": fee,
                "spendDatoshi": 1,
                "simulationTicket": ticket,
                "signers": signer,
            }]),
        );
        assert_eq!(wrong_sess["decision"], "denied");

        // Matching session succeeds once, replay denied.
        let ok = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "sess-a",
                "scriptHash": hash,
                "feeDatoshi": fee,
                "spendDatoshi": 1,
                "simulationTicket": ticket,
                "signers": signer,
            }]),
        );
        assert_eq!(ok["decision"], "approved");
        let replay = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "sess-a",
                "scriptHash": hash,
                "feeDatoshi": fee,
                "spendDatoshi": 1,
                "simulationTicket": ticket,
                "signers": signer,
            }]),
        );
        assert_eq!(replay["decision"], "denied");

        // Suppressed MCP preview must NOT register a usable ticket.
        let preview = crate::smart_contract::invocation::agent_simulate_transaction_preview(
            &server,
            &[json!(b64), signer.clone()],
        )
        .unwrap();
        let preview_ticket = preview["simulationTicket"].as_str().unwrap();
        let preview_eval = call(
            &server,
            "experimental_agentpolicyevaluate",
            json!([{
                "sessionId": "sess-a",
                "scriptHash": hash,
                "feeDatoshi": fee,
                "spendDatoshi": 1,
                "simulationTicket": preview_ticket,
                "signers": signer,
            }]),
        );
        assert_eq!(preview_eval["decision"], "denied");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn gas_transfer_false_and_missing_signers_rejected() {
        let system = test_system();
        let config = crate::RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        };
        let mut server = RpcServer::new(system, config);
        server.register_handlers(RpcServerSmartContract::register_handlers());

        let from = neo_primitives::UInt160::from([0x33; 20]);
        let to = neo_primitives::UInt160::from([0x44; 20]);
        let gas_hash = neo_execution::NativeContract::hash(&neo_execution::GasToken::new());
        let mut sb = neo_vm::ScriptBuilder::new();
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(1);
        sb.emit_push_byte_array(&to.as_bytes());
        sb.emit_push_byte_array(&from.as_bytes());
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(i64::from(neo_primitives::CallFlags::ALL.bits()));
        sb.emit_push_string("transfer");
        sb.emit_push_byte_array(&gas_hash.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("call");
        sb.emit_opcode(OpCode::DROP);
        sb.emit_opcode(OpCode::RET);
        let b64 = base64::engine::general_purpose::STANDARD.encode(sb.to_array());

        let no_signer = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([b64, []]),
        );
        assert_eq!(no_signer["approved"], false);
        let risks = no_signer["summary"]["risks"].as_array().unwrap();
        assert!(risks.contains(&json!("missing_signers")), "{risks:?}");
        assert!(
            risks.contains(&json!("witness_or_transfer_rejected")),
            "{risks:?}"
        );

        let unrelated = json!([{
            "account": neo_primitives::UInt160::from([0x55; 20]).to_string(),
            "scopes": "CalledByEntry",
        }]);
        let bad_signer = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([b64, unrelated]),
        );
        assert_eq!(bad_signer["approved"], false);
        let bad_risks = bad_signer["summary"]["risks"].as_array().unwrap();
        assert!(
            !bad_risks.contains(&json!("missing_signers")),
            "{bad_risks:?}"
        );
        assert!(
            bad_risks.contains(&json!("witness_or_transfer_rejected")),
            "{bad_risks:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn caught_exception_inside_nep17_transfer_is_rejected() {
        use neo_execution::contract_state::{ContractState, NefFile};
        use neo_execution::manifest::{
            ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
        };
        use neo_execution::native::contract_management::{ContractManagement, PREFIX_CONTRACT};
        use neo_primitives::ContractParameterType;
        use neo_primitives::codec::Serializable;
        use neo_storage::{StorageItem, StorageKey};

        let system = test_system();
        let mut contract_sb = neo_vm::ScriptBuilder::new();
        contract_sb.emit_push_string("boom");
        contract_sb.emit_opcode(OpCode::THROW);
        let nef = NefFile::new("throw-token".to_string(), contract_sb.to_array());
        let mut manifest = ContractManifest::new("ThrowToken".to_string());
        manifest.supported_standards.push("NEP-17".to_string());
        manifest.abi = ContractAbi::new(
            vec![
                ContractMethodDescriptor::new(
                    "transfer".to_string(),
                    vec![
                        ContractParameterDefinition::new(
                            "from".to_string(),
                            ContractParameterType::Hash160,
                        )
                        .unwrap(),
                        ContractParameterDefinition::new(
                            "to".to_string(),
                            ContractParameterType::Hash160,
                        )
                        .unwrap(),
                        ContractParameterDefinition::new(
                            "amount".to_string(),
                            ContractParameterType::Integer,
                        )
                        .unwrap(),
                        ContractParameterDefinition::new(
                            "data".to_string(),
                            ContractParameterType::Any,
                        )
                        .unwrap(),
                    ],
                    ContractParameterType::Boolean,
                    0,
                    false,
                )
                .unwrap(),
            ],
            vec![],
        );
        let token_hash = ContractState::calculate_hash(
            &neo_primitives::UInt160::zero(),
            nef.checksum,
            &manifest.name,
        );
        let contract = ContractState::new(15, token_hash, nef, manifest);
        let mut writer = neo_primitives::codec::BinaryWriter::new();
        contract.serialize(&mut writer).unwrap();
        let store = system.store();
        let mut snap = store.snapshot();
        Arc::get_mut(&mut snap)
            .unwrap()
            .put(
                StorageKey::create_with_uint160(
                    ContractManagement::ID,
                    PREFIX_CONTRACT,
                    &token_hash,
                )
                .to_array(),
                writer.into_bytes(),
            )
            .unwrap();
        Arc::get_mut(&mut snap).unwrap().try_commit().unwrap();
        let _ = StorageItem::default();

        let config = crate::RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        };
        let mut server = RpcServer::new(system, config);
        server.register_handlers(RpcServerSmartContract::register_handlers());

        let from = neo_primitives::UInt160::from([0x33; 20]);
        let to = neo_primitives::UInt160::from([0x44; 20]);
        // TRY(catch_off, 0) { Call(token, "transfer", ALL, [from, to, 1, null]); ENDTRY(end_off) }
        // CATCH: DROP; ENDTRY(+2); RET
        let mut inner = neo_vm::ScriptBuilder::new();
        inner.emit_opcode(OpCode::PUSHNULL);
        inner.emit_push_int(1);
        inner.emit_push_byte_array(&to.as_bytes());
        inner.emit_push_byte_array(&from.as_bytes());
        inner.emit_push_int(4);
        inner.emit_opcode(OpCode::PACK);
        inner.emit_push_int(i64::from(neo_primitives::CallFlags::ALL.bits()));
        inner.emit_push_string("transfer");
        inner.emit_push_byte_array(&token_hash.as_bytes());
        inner.emit_syscall("System.Contract.Call").unwrap();
        inner.emit_opcode(OpCode::DROP);
        let body = inner.to_array();
        let mut script = Vec::new();
        // TRY: 3-byte opcode (catch_rel, finally_rel)
        let catch_rel = (3 + body.len() + 2) as i8;
        script.push(OpCode::TRY.byte());
        script.push(catch_rel as u8);
        script.push(0);
        script.extend_from_slice(&body);
        // ENDTRY past catch block (DROP + ENDTRY)
        script.push(OpCode::ENDTRY.byte());
        script.push(5); // relative to ENDTRY: 2 + 1(DROP) + 2(ENDTRY) = 5 -> lands on RET
        // CATCH handler
        script.push(OpCode::DROP.byte());
        script.push(OpCode::ENDTRY.byte());
        script.push(2); // lands on RET
        script.push(OpCode::RET.byte());

        let b64 = base64::engine::general_purpose::STANDARD.encode(script);
        let signer = json!([{ "account": from.to_string(), "scopes": "CalledByEntry" }]);
        let sim = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([b64, signer]),
        );
        assert_eq!(sim["summary"]["state"], "HALT", "{sim}");
        assert_eq!(sim["approved"], false, "{sim}");
        let risks = sim["summary"]["risks"].as_array().unwrap();
        assert!(
            risks.contains(&json!("witness_or_transfer_rejected")),
            "{risks:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn finally_ret_rollback_inside_nep17_transfer_is_rejected() {
        use neo_execution::contract_state::{ContractState, NefFile};
        use neo_execution::manifest::{
            ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
        };
        use neo_execution::native::contract_management::{ContractManagement, PREFIX_CONTRACT};
        use neo_primitives::ContractParameterType;
        use neo_primitives::codec::Serializable;
        use neo_storage::StorageKey;

        let system = test_system();
        // INITSLOT 0, 4; TRY(catch=0, finally=+5) { PUSH1; THROW } finally { PUSH1; RET }
        let transfer_script = vec![
            OpCode::INITSLOT.byte(),
            0,
            4,
            OpCode::TRY.byte(),
            0,
            5,
            OpCode::PUSH1.byte(),
            OpCode::THROW.byte(),
            OpCode::PUSH1.byte(),
            OpCode::RET.byte(),
        ];
        let nef = NefFile::new("finally-token".to_string(), transfer_script);
        let mut manifest = ContractManifest::new("FinallyToken".to_string());
        manifest.supported_standards.push("NEP-17".to_string());
        manifest.abi = ContractAbi::new(
            vec![
                ContractMethodDescriptor::new(
                    "transfer".to_string(),
                    vec![
                        ContractParameterDefinition::new(
                            "from".to_string(),
                            ContractParameterType::Hash160,
                        )
                        .unwrap(),
                        ContractParameterDefinition::new(
                            "to".to_string(),
                            ContractParameterType::Hash160,
                        )
                        .unwrap(),
                        ContractParameterDefinition::new(
                            "amount".to_string(),
                            ContractParameterType::Integer,
                        )
                        .unwrap(),
                        ContractParameterDefinition::new(
                            "data".to_string(),
                            ContractParameterType::Any,
                        )
                        .unwrap(),
                    ],
                    ContractParameterType::Boolean,
                    0,
                    false,
                )
                .unwrap(),
            ],
            vec![],
        );
        let token_hash = ContractState::calculate_hash(
            &neo_primitives::UInt160::zero(),
            nef.checksum,
            &manifest.name,
        );
        let contract = ContractState::new(16, token_hash, nef, manifest);
        let mut writer = neo_primitives::codec::BinaryWriter::new();
        contract.serialize(&mut writer).unwrap();
        let store = system.store();
        let mut snap = store.snapshot();
        Arc::get_mut(&mut snap)
            .unwrap()
            .put(
                StorageKey::create_with_uint160(
                    ContractManagement::ID,
                    PREFIX_CONTRACT,
                    &token_hash,
                )
                .to_array(),
                writer.into_bytes(),
            )
            .unwrap();
        Arc::get_mut(&mut snap).unwrap().try_commit().unwrap();

        let config = crate::RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        };
        let mut server = RpcServer::new(system, config);
        server.register_handlers(RpcServerSmartContract::register_handlers());

        let from = neo_primitives::UInt160::from([0x55; 20]);
        let to = neo_primitives::UInt160::from([0x66; 20]);
        let mut caller = neo_vm::ScriptBuilder::new();
        caller.emit_opcode(OpCode::PUSHNULL);
        caller.emit_push_int(1);
        caller.emit_push_byte_array(&to.as_bytes());
        caller.emit_push_byte_array(&from.as_bytes());
        caller.emit_push_int(4);
        caller.emit_opcode(OpCode::PACK);
        caller.emit_push_int(i64::from(neo_primitives::CallFlags::ALL.bits()));
        caller.emit_push_string("transfer");
        caller.emit_push_byte_array(&token_hash.as_bytes());
        caller.emit_syscall("System.Contract.Call").unwrap();
        caller.emit_opcode(OpCode::DROP);
        caller.emit_opcode(OpCode::RET);

        let b64 = base64::engine::general_purpose::STANDARD.encode(caller.to_array());
        let signer = json!([{ "account": from.to_string(), "scopes": "CalledByEntry" }]);
        let sim = call(
            &server,
            "experimental_agentsimulatetransaction",
            json!([b64, signer]),
        );
        assert_eq!(sim["summary"]["state"], "HALT", "{sim}");
        assert_eq!(sim["approved"], false, "{sim}");
        let risks = sim["summary"]["risks"].as_array().unwrap();
        assert!(
            risks.contains(&json!("witness_or_transfer_rejected")),
            "{risks:?}"
        );
    }
}
