//! Explicit operator-initiated reviews use the configured, budgeted model
//! provider. This path has no action executor, signer, store or host callbacks.

use super::AiAgentRuntime;
use crate::ai_agent::{ModelProvider, ModelRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

mod council;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    held: bool,
    quarantined: bool,
    verified: bool,
    remaining_blocks: u32,
    size_kib: u32,
    script_kib: u32,
    sender_pending: u32,
    signers: u32,
    witnesses: u32,
    attributes: u32,
    fee_per_byte_bucket: u64,
    // Local flags choose the set of relevant checks. The model still sees
    // only the original redacted observations and the fixed vocabulary.
    #[serde(default, skip_serializing)]
    near_expiry: bool,
    #[serde(default, skip_serializing)]
    large_script: bool,
    #[serde(default, skip_serializing)]
    sender_cluster: bool,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Check {
    Expiry,
    Witnesses,
    Fees,
    SenderActivity,
    Script,
    LocalPolicy,
    Sync,
    Peers,
    Consensus,
    Timing,
    Issuance,
    FeeSchedule,
    Registration,
    AttributeFee,
    DeploymentFee,
    ValidityWindow,
    Traceability,
    NotaryWindow,
    TemporaryStorage,
    OraclePrice,
    AccountBlock,
    AccountRelease,
    Designation,
    CallOrder,
    Cosigners,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Advice {
    checks: Vec<Check>,
}

impl Evidence {
    // Keep the vocabulary local and closed. The provider can rank checks,
    // but cannot supply prose about confirmation, fraud or signing.
    fn review_checks(&self) -> (Vec<Check>, Vec<Check>) {
        let mut priorities = Vec::new();
        if self.held || self.quarantined {
            priorities.push(Check::LocalPolicy);
        }
        let expired = self.remaining_blocks == 0;
        if expired || self.near_expiry {
            priorities.push(Check::Expiry);
        }
        if self.signers != self.witnesses {
            priorities.push(Check::Witnesses);
        }
        if self.large_script {
            priorities.push(Check::Script);
        }
        if self.sender_cluster {
            priorities.push(Check::SenderActivity);
        }
        let mut choices = priorities.clone();
        for check in [Check::Fees, Check::Witnesses, Check::Script, Check::Expiry] {
            if !choices.contains(&check) {
                choices.push(check);
            }
        }
        // A verified pending transfer alone tells us nothing about network
        // progress. Suggest node-wide checks only for pending verification
        // or an imminent deadline, never as an explanation for a local hold.
        if !expired && !self.held && !self.quarantined && (!self.verified || self.near_expiry) {
            choices.extend([Check::Sync, Check::Peers]);
            if self.near_expiry {
                choices.push(Check::Consensus);
            }
        }
        (priorities, choices)
    }
}

fn request(input: Value) -> anyhow::Result<(ModelRequest, Vec<Check>)> {
    // Serialize again from a closed schema. A future addition to the console
    // cannot accidentally forward transaction or operator-controlled text.
    if input.get("council").is_some() {
        return council::request(input);
    }
    let evidence: Evidence = serde_json::from_value(input)?;
    let (priorities, choices) = evidence.review_checks();
    let request = ModelRequest {
        system_instruction: format!(
            concat!(
                "You rank follow-up checks on one unconfirmed Neo transaction. ",
                "Use the numeric evidence to advise a human. A verified transaction is only in the local pool. ",
                "Allowed check IDs: {}. Priority signals: {}. Include the top priority signal when present. ",
                "Select two different check IDs. Respond with a JSON object with only key \"checks\" ",
                "and an array of strings. No explanation."
            ),
            serde_json::to_string(&choices)?,
            serde_json::to_string(&priorities)?,
        ),
        evidence_json: serde_json::to_string(&evidence)?,
        max_output_tokens: 128,
    };
    Ok((request, choices))
}

fn validate(content: &str, choices: &[Check]) -> anyhow::Result<Value> {
    anyhow::ensure!(content.len() <= 4096, "advice too long");
    let advice: Advice = serde_json::from_str(content)?;
    anyhow::ensure!(
        (1..=4).contains(&advice.checks.len()),
        "invalid check count"
    );
    for (index, check) in advice.checks.iter().enumerate() {
        anyhow::ensure!(
            choices.contains(check),
            "check unavailable for this transaction"
        );
        anyhow::ensure!(!advice.checks[..index].contains(check), "duplicate check");
    }
    if choices.iter().any(Check::is_council_topic) {
        anyhow::ensure!(
            advice.checks.len() == 2 && advice.checks[0].is_council_topic(),
            "missing governance check"
        );
    }
    Ok(serde_json::to_value(advice)?)
}

impl AiAgentRuntime {
    /// Submit only closed-schema, de-identified evidence to the existing provider.
    /// The caller must obtain operator consent. This produces inert advice only.
    pub async fn advise_transaction(&self, features: Value) -> anyhow::Result<Value> {
        let provider = self
            .inner
            .model_provider
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("model disabled"))?;
        let (input, choices) = request(features)?;
        let response =
            tokio::time::timeout(Duration::from_secs(25), provider.complete(input)).await??;
        validate(&response.content, &choices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_prioritizes_checks_without_claiming_a_pending_transaction_is_final() {
        let choices = [
            Check::LocalPolicy,
            Check::SenderActivity,
            Check::Fees,
            Check::Expiry,
        ];
        let wrong = r#"{"summary":"Payment confirmed on chain.","checks":["fees"]}"#;
        assert!(validate(wrong, &choices).is_err());
        assert!(validate(r#"{"checks":["expiry","expiry"]}"#, &choices).is_err());
        assert_eq!(
            validate(r#"{"checks":["local_policy","sender_activity"]}"#, &choices).unwrap(),
            json!({"checks":["local_policy","sender_activity"]})
        );
    }

    #[test]
    fn node_checks_are_tied_to_pending_verification_or_near_expiry() {
        let mut evidence = json!({"held":false,"quarantined":false,"verified":true,"remaining_blocks":50,
            "size_kib":1,"script_kib":1,"sender_pending":1,"signers":1,"witnesses":1,
            "attributes":0,"fee_per_byte_bucket":3});
        let (_, normal) = request(evidence.clone()).unwrap();
        assert!(validate(r#"{"checks":["consensus","peers"]}"#, &normal).is_err());
        evidence["verified"] = json!(false);
        let (_, pending) = request(evidence.clone()).unwrap();
        assert!(validate(r#"{"checks":["sync","peers"]}"#, &pending).is_ok());
        assert!(validate(r#"{"checks":["consensus"]}"#, &pending).is_err());
        evidence["remaining_blocks"] = json!(2);
        evidence["near_expiry"] = json!(true);
        let (prompt, expiring) = request(evidence.clone()).unwrap();
        assert!(validate(r#"{"checks":["expiry","consensus"]}"#, &expiring).is_ok());
        assert!(!prompt.evidence_json.contains("near_expiry"));
        // A legacy caller can mark an expired row as near expiry. Do not
        // treat a missed local deadline as evidence of a network stall.
        let mut expired = evidence.clone();
        expired["remaining_blocks"] = json!(0);
        for near in [false, true] {
            expired["near_expiry"] = json!(near);
            let (prompt, choices) = request(expired.clone()).unwrap();
            assert!(
                prompt
                    .system_instruction
                    .contains("Priority signals: [\"expiry\"]")
            );
            for check in ["consensus", "peers", "sync"] {
                assert!(validate(&json!({"checks":[check]}).to_string(), &choices).is_err());
            }
        }
        evidence["quarantined"] = json!(true);
        let (_, isolated) = request(evidence).unwrap();
        assert!(validate(r#"{"checks":["local_policy","expiry"]}"#, &isolated).is_ok());
        assert!(validate(r#"{"checks":["sync"]}"#, &isolated).is_err());
    }

    #[test]
    fn council_ranks_only_checks_for_the_decoded_calls() {
        let evidence = json!({"council":{
            "remaining_blocks":25,"members":4,"threshold":3,"verified":1,
            "near_fee_limit":false,"tight_network_fee":true,"tight_system_fee":false,
            "changes":[{"topic":"issuance","delta_band":-2,"targets":0}]
        }});
        let (prompt, choices) = request(evidence.clone()).unwrap();
        assert!(prompt.system_instruction.contains("Council"));
        assert!(!prompt.system_instruction.contains("local pool"));
        assert_eq!(
            serde_json::from_str::<Value>(&prompt.evidence_json).unwrap(),
            evidence["council"]
        );
        assert!(validate(r#"{"checks":["issuance","fees"]}"#, &choices).is_ok());
        for bad in [
            r#"{"checks":["timing"]}"#,
            r#"{"checks":["issuance"]}"#,
            r#"{"checks":["fees","issuance"]}"#,
            r#"{"checks":["issuance","fees","expiry"]}"#,
            r#"{"checks":[{"check":"fees"},{"check":"cosigners"}]}"#,
            r#"{"checks":["call_order","issuance"]}"#,
            r#"{"checks":["fees","expiry"]}"#,
            r#"{"checks":["issuance","sender_activity"]}"#,
            r#"{"checks":["issuance","issuance"]}"#,
            r#"{"checks":["issuance"],"approve":true}"#,
        ] {
            assert!(validate(bad, &choices).is_err(), "{bad}");
        }
        for topic in [
            "attribute_fee",
            "deployment_fee",
            "validity_window",
            "traceability",
            "notary_window",
            "temporary_storage",
        ] {
            let mut single = evidence.clone();
            single["council"]["changes"][0]["topic"] = json!(topic);
            let (_, allowed) = request(single).unwrap();
            let answer = json!({"checks":[topic,"expiry"]}).to_string();
            assert!(validate(&answer, &allowed).is_ok());
            assert!(validate(&answer, &choices).is_err());
        }
        let mut signed = evidence.clone();
        signed["council"]["verified"] = json!(3);
        let (_, choices) = request(signed).unwrap();
        assert!(validate(r#"{"checks":["issuance","fees"]}"#, &choices).is_ok());
        assert!(validate(r#"{"checks":["issuance","cosigners"]}"#, &choices).is_err());

        let mut multi = evidence.clone();
        multi["council"]["changes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"topic":"designation","delta_band":null,"targets":3}));
        let (_, choices) = request(multi).unwrap();
        assert!(validate(r#"{"checks":["designation","call_order"]}"#, &choices).is_ok());
        for (field, value) in [
            ("hash", json!("do not send")),
            ("title", json!("arbitrary text")),
            ("threshold", json!(1)),
            ("verified", json!(4)),
            ("changes", json!([])),
        ] {
            let mut invalid = evidence.clone();
            invalid["council"][field] = value;
            assert!(request(invalid).is_err(), "{field}");
        }
        for (field, value) in [
            ("script", json!("no raw script")),
            ("public_key", json!("no identifiers")),
            ("topic", json!("sign")),
            ("topic", json!("expiry")),
            ("delta_band", json!(-4)),
            ("targets", json!(33)),
            ("targets", json!(1)),
        ] {
            let mut invalid = evidence.clone();
            invalid["council"]["changes"][0][field] = value;
            assert!(request(invalid).is_err(), "{field}");
        }
        let mut cross = evidence;
        cross["operator_note"] = json!("private");
        assert!(request(cross).is_err());
    }

    #[test]
    fn only_numeric_features_and_bounded_advice_are_accepted() {
        let facts = json!({"held":true,"quarantined":false,"verified":false,"remaining_blocks":2,
            "size_kib":1,"script_kib":1,"sender_pending":0,"signers":1,"witnesses":1,
            "attributes":0,"fee_per_byte_bucket":3});
        let (prompt, choices) = request(facts.clone()).unwrap();
        assert!(prompt.system_instruction.contains("local_policy"));
        assert!(!prompt.system_instruction.contains("sender_activity"));
        assert!(validate(r#"{"checks":["sender_activity"]}"#, &choices).is_err());
        let evidence = prompt.evidence_json;
        assert_eq!(serde_json::from_str::<Value>(&evidence).unwrap(), facts);
        let mut unknown = facts.clone();
        unknown["operator_note"] = json!("must stay local");
        assert!(request(unknown).is_err());
        let mut wrong_type = facts;
        wrong_type["attributes"] = json!("private");
        assert!(request(wrong_type).is_err());
        assert!(validate(r#"{"checks":["fees","witnesses"]}"#, &choices).is_ok());
        assert!(
            validate(
                r#"{"checks":["fees","script","witnesses","local_policy"]}"#,
                &choices
            )
            .is_ok()
        );
        for bad in [
            r#"{"checks":[]}"#,
            r#"{"checks":["sign"]}"#,
            r#"{"checks":["fees"],"action":"release"}"#,
            r#"{"checks":["witnesses","expiry","local_policy","fees","script"]}"#,
            r#"{"checks":"fees"}"#,
            r#"{"checks":["<em>fees</em>"]}"#,
        ] {
            assert!(validate(bad, &choices).is_err());
        }
    }
}
