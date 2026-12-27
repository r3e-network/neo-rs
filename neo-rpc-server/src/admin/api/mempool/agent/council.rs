//! Read-only Council review on the Agent simulation lane. No signing or
//! proposal service is passed to the inspector.

use super::AdminMempool;
use neo_execution::native::Role;
use serde_json::{Value, json};

pub(super) const REVIEW: &str = "neo_review_council_transaction";
const BODY_LIMIT: usize = crate::admin::api::MAX_BODY_BYTES as usize;
const INVALID: &str = "expected only a nonempty Council transaction or N3 context in payload";
const OVERSIZE: &str = "manual Council request exceeds 64 KiB after JSON escaping";
const INCOMPLETE: &str = "Council review incomplete. Check the local ledger, committee, transaction, expiry, fees and simulation limits.";

fn manual(payload: &str) -> Value {
    json!({"kind":"council","source":"manual","payload":payload})
}

pub(super) fn tool() -> Value {
    json!({
        "name": REVIEW,
        "description": "Review a local Council transaction for a human operator. Supply N3 transaction hex, Base64, transaction JSON or a signing context as text. Complete signatures are accepted for inspection before inclusion. No site access, model, signing, approval or relay. HALT describes only a local simulation. The escaped manual request must fit in 64 KiB.",
        "inputSchema": {"type":"object","additionalProperties":false,"required":["payload"],
            "properties":{"payload":{"type":"string","minLength":1,
                "maxLength":BODY_LIMIT - manual("").to_string().len()}}},
        "annotations":{"readOnlyHint":true,"destructiveHint":false,
            "idempotentHint":true,"openWorldHint":false}
    })
}

fn request(args: &Value) -> Result<Value, &'static str> {
    let payload = args
        .as_object()
        .filter(|obj| obj.len() == 1)
        .and_then(|obj| obj.get("payload"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or(INVALID)?;
    if payload.len() > BODY_LIMIT {
        return Err(OVERSIZE);
    }
    // Match the size of the equivalent HTTP review, including JSON escapes.
    let input = manual(payload);
    if input.to_string().len() > BODY_LIMIT {
        return Err(OVERSIZE);
    }
    Ok(input)
}

pub(super) fn review(pool: &AdminMempool, args: &Value) -> Result<Value, &'static str> {
    let input = request(args)?;
    let tx = crate::RpcServerWallet::inspect_council(&pool.system, &input, pool.simulation_limit)
        .map_err(|_| INCOMPLETE)?;
    report(&tx, pool.simulation_limit)
}

pub(super) fn pending(
    pool: &AdminMempool,
    hash: &neo_primitives::UInt256,
    revision: &str,
) -> Result<Value, &'static str> {
    let tx = pool
        .inspect_pending_council(hash, revision)
        .map_err(|_| INCOMPLETE)?;
    let mut view = report(&tx, pool.simulation_limit)?;
    view["source"] = json!("mempool");
    view["review_revision"] = json!(revision);
    Ok(view)
}

// Select fields explicitly. Even successful browser previews contain the
// complete unsigned transaction, committee identities and signing payload.
fn report(tx: &Value, limit: i64) -> Result<Value, &'static str> {
    let simulation = &tx["simulation"];
    if tx["kind"] != "council"
        || !matches!(tx["source"].as_str(), Some("manual" | "mempool"))
        || simulation["vmstate"] != "HALT"
        || simulation["timed_out"] != false
        || simulation["system_fee_sufficient"] != true
    {
        return Err(INCOMPLETE);
    }
    let mut calls = Vec::new();
    for call in tx["calls"].as_array().ok_or(INCOMPLETE)? {
        // The native ABI decoder supplies canonical decimal strings, account
        // hashes or the ordered public targets of a role designation.
        let mut row = json!({
            "contract":call["contract"],"method":call["method"],"flags":call["flags"],
            "arguments":call["arguments"],"current":call["current"]
        });
        if call["method"] == "designateAsRole" {
            let role = call["arguments"][0]
                .as_str()
                .and_then(|s| s.parse().ok())
                .and_then(Role::from_byte)
                .ok_or(INCOMPLETE)?;
            row["role_name"] = json!(role.name());
            row["active_keys"] = call["active_keys"].clone();
            row["scheduled_keys"] = call["scheduled_keys"].clone();
            if matches!(role, Role::Oracle | Role::StateValidator) {
                row["handover"] = call["handover"].as_object().map_or(Value::Null, |plan| {
                    json!({
                        "baseline":plan.get("baseline"),
                        "baseline_nodes":plan.get("baseline_nodes"),
                        "baseline_required":plan.get("baseline_required"),
                        "proposed_nodes":plan.get("proposed_nodes"),
                        "proposed_required":plan.get("proposed_required"),
                        "retained":plan.get("retained"),
                        "minimum_new_signers":plan.get("minimum_new_signers"),
                        "earliest_height":plan.get("earliest_height")
                    })
                });
            }
        }
        calls.push(row);
    }
    let members = tx["members"].as_array().ok_or(INCOMPLETE)?.len();
    let issuance = tx["issuance"].as_object().map(|estimate| {
        json!({
            "target_ms":estimate.get("target_ms"),
            "proposed_target_ms":estimate.get("proposed_target_ms"),
            "gas_per_block":estimate.get("gas_per_block"),
            "scheduled_gas_per_block":estimate.get("scheduled_gas_per_block"),
            "proposed_gas_per_block":estimate.get("proposed_gas_per_block"),
            "daily_datoshi":estimate.get("daily_datoshi"),
            "proposed_daily_datoshi":estimate.get("proposed_daily_datoshi"),
            "direction":estimate.get("direction")
        })
    });
    Ok(json!({
        "read_only":true,"hash":tx["hash"],"network_magic":tx["network_magic"],
        "block_height":tx["block_height"],"block_hash":tx["block_hash"],
        "valid_until_block":tx["valid_until_block"],"scope":tx["scope"],
        "committee_hash":tx["committee_hash"],"committee_address":tx["committee_address"],
        "member_count":members,"threshold":tx["threshold"],"signature_count":tx["signature_count"],
        "system_fee":tx["system_fee"],"network_fee":tx["network_fee"],
        "min_network_fee":tx["min_network_fee"],"total_fees":tx["total_fees"],
        "calls":calls,"issuance":issuance,"work_limit":limit.to_string(),
        "timeout_ms":crate::session::DEFAULT_RPC_VM_TIMEOUT.as_millis(),
        "simulation":{"vmstate":simulation["vmstate"],"timed_out":simulation["timed_out"],
            "gasconsumed":simulation["gasconsumed"],"rpc_gas_capped":simulation["rpc_gas_capped"],
            "system_fee_sufficient":simulation["system_fee_sufficient"]}
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn council_agent_checks_exact_encoded_limits_and_manual_shape() {
        for args in [
            json!(null),
            json!({}),
            json!({"payload": null}),
            json!({"payload": {}}),
            json!({"payload":" \n "}),
            json!({"payload":"01","source":"manual"}),
            json!({"payload":"01","proposal":null}),
            json!({"source":"neo3scan","proposal":{}}),
        ] {
            assert_eq!(request(&args), Err(INVALID));
        }
        let max = tool()["inputSchema"]["properties"]["payload"]["maxLength"]
            .as_u64()
            .unwrap() as usize;
        let text = "a".repeat(max);
        assert_eq!(
            request(&json!({"payload":text})).unwrap().to_string().len(),
            BODY_LIMIT
        );
        for payload in [
            text + "x",
            "\"".repeat(max / 2 + 1),
            "界".repeat(max / 3 + 1),
        ] {
            assert_eq!(request(&json!({"payload":payload})), Err(OVERSIZE));
        }
    }

    #[test]
    fn council_agent_preserves_targets_and_exact_integers_without_signing_material() {
        let mut tx = json!({
            "kind":"council","source":"manual","members":["omitted"],"verified_signers":["omitted"],
            "script":"omitted","unsigned_tx":"omitted","context":"omitted","commitment":"omitted",
            "public_key":"omitted","signature":"omitted","challenge":"omitted","review_id":"omitted",
            "total_fees":"9007199254740993",
            "simulation":{"vmstate":"HALT","gasconsumed":"1","timed_out":false,
                "system_fee_sufficient":true,"exception":"omitted"},
            "calls":[
                {"contract":"policy","method":"setFeePerByte","arguments":["9007199254740993"],
                    "current":"9007199254740992","flags":3,"description":"omitted"},
                {"method":"blockAccount","arguments":["account"],"current":false},
                {"method":"designateAsRole","arguments":["8",["second","first"]],"current":2,
                  "active_keys":["first","previous"],"scheduled_keys":["next","first"]}
            ]
        });
        let handover = json!({"baseline":"scheduled","baseline_nodes":2,"baseline_required":2,
            "proposed_nodes":2,"proposed_required":2,"retained":1,"minimum_new_signers":1,
            "earliest_height":12});
        tx["calls"][2]["handover"] = handover.clone();
        tx["calls"][2]["handover"]["extra"] = json!("omitted");
        for role in Role::all() {
            tx["calls"][2]["arguments"][0] = json!(role.to_byte().to_string());
            let view = report(&tx, 10).unwrap();
            assert!(!view.to_string().contains("omitted"));
            assert_eq!(view["total_fees"], "9007199254740993");
            assert_eq!(view["calls"][0]["current"], "9007199254740992");
            assert_eq!(view["calls"][0]["arguments"][0], "9007199254740993");
            assert_eq!(view["calls"][1]["current"], false);
            assert_eq!(view["calls"][2]["arguments"], tx["calls"][2]["arguments"]);
            assert_eq!(view["calls"][2]["role_name"], role.name());
            if matches!(role, Role::Oracle | Role::StateValidator) {
                assert_eq!(view["calls"][2]["handover"], handover);
            } else {
                assert!(view["calls"][2].get("handover").is_none());
            }
            assert_eq!(
                view["calls"][2]["scheduled_keys"],
                tx["calls"][2]["scheduled_keys"]
            );
        }
        tx["simulation"]["timed_out"] = json!(true);
        assert_eq!(report(&tx, 10), Err(INCOMPLETE));
    }
}
