//! Governance advice uses a vocabulary separate from mempool admission.
//! Even a provider configured on another host receives no governance
//! payload, exact price, origin, address, key, signature or proposal text.
use super::{Check, ModelRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    council: Evidence,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    remaining_blocks: u32,
    members: u16,
    threshold: u16,
    verified: u16,
    near_fee_limit: Option<bool>,
    tight_system_fee: bool,
    tight_network_fee: bool,
    changes: Vec<Change>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    topic: Check,
    delta_band: Option<i8>,
    targets: u8,
}

impl Check {
    pub(super) fn is_council_topic(&self) -> bool {
        use Check::*;
        matches!(
            self,
            Timing
                | Issuance
                | FeeSchedule
                | Registration
                | AttributeFee
                | DeploymentFee
                | ValidityWindow
                | Traceability
                | NotaryWindow
                | TemporaryStorage
                | OraclePrice
                | AccountBlock
                | AccountRelease
                | Designation
        )
    }
}

impl Change {
    fn validate(&self) -> bool {
        match self.topic {
            Check::Designation => (1..=32).contains(&self.targets) && self.delta_band.is_none(),
            Check::AccountBlock | Check::AccountRelease => {
                self.targets == 0 && self.delta_band.is_none()
            }
            topic => {
                topic.is_council_topic()
                    && self.targets == 0
                    && self.delta_band.is_none_or(|b| (-3..=3).contains(&b))
            }
        }
    }
}

pub(super) fn request(input: Value) -> anyhow::Result<(ModelRequest, Vec<Check>)> {
    let evidence = serde_json::from_value::<Input>(input)?.council;
    anyhow::ensure!(
        evidence.members > 0
            && evidence.threshold == evidence.members / 2 + 1
            && evidence.verified <= evidence.threshold
            && evidence.remaining_blocks > 0
            && (1..=16).contains(&evidence.changes.len()),
        "invalid Council preview"
    );
    let mut choices = Vec::new();
    for change in &evidence.changes {
        anyhow::ensure!(change.validate(), "invalid governance observation");
        if !choices.contains(&change.topic) {
            choices.push(change.topic);
        }
    }
    let topics = serde_json::to_string(&choices)?;
    if evidence.changes.len() > 1 {
        choices.push(Check::CallOrder);
    }
    choices.extend([Check::Fees, Check::Expiry]);
    if evidence.verified < evidence.threshold {
        choices.push(Check::Cosigners);
    }
    let request = ModelRequest {
        system_instruction: format!(
            concat!(
                "Rank two checks for a human reviewing a Neo N3 Council transaction. ",
                "A successful simulation is not approval. Use change size, joint effects, signatures still needed, ",
                "remaining blocks and fee pressure. Higher absolute delta_band means bigger change. ",
                "Negative means decrease. Return only a JSON object with key \"checks\" and an array of exactly ",
                "two different strings. The first string must be an exact ID from {}. The second string must be ",
                "a different exact ID from {}. No nested objects or explanations."
            ),
            topics,
            serde_json::to_string(&choices)?
        ),
        evidence_json: serde_json::to_string(&evidence)?,
        max_output_tokens: 128,
    };
    Ok((request, choices))
}
