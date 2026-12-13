use neo_codec::witness_rule::WitnessRule;
use neo_cryptography::{ECCurve, ECPoint};
use neo_json::JToken;
use neo_primitives::WitnessScope;
use neo_primitives::witness_rule::{WitnessCondition, parse_group_bytes};
use neo_protocol::payloads::signer::{MAX_SIGNER_SUBITEMS, Signer};
use neo_protocol::payloads::transaction::MAX_TRANSACTION_ATTRIBUTES;
use neo_protocol::witness::Witness;

use super::super::model::SignersAndWitnesses;
use super::super::rpc_exception::RpcException;
use super::super::rpc_helpers::{decode_trimmed_base64_text, invalid_params};
use super::{
    ConversionContext, expect_array, expect_object, expect_string, jtoken_to_serde, parse_address,
    parse_uint160,
};

pub(super) fn parse_signers_and_witnesses(
    token: &JToken,
    ctx: &ConversionContext,
) -> Result<SignersAndWitnesses, RpcException> {
    let array = expect_array(token)?;
    if array.count() > MAX_TRANSACTION_ATTRIBUTES {
        return Err(invalid_params("Max allowed signers exceeded"));
    }

    let mut signers = Vec::with_capacity(array.count());
    let mut optional_witnesses = Vec::with_capacity(array.count());

    for (index, entry) in array.children().iter().enumerate() {
        let token = entry
            .as_ref()
            .ok_or_else(|| invalid_params(format!("Invalid signer entry at index {index}")))?;
        let obj = expect_object(token)?;

        let signer_token = obj.get("signer").unwrap_or(token);
        let signer = parse_signer(signer_token, ctx)?;
        signers.push(signer);

        let witness = if let Some(witness_token) = obj.get("witness") {
            if matches!(witness_token, JToken::Null) {
                None
            } else {
                Some(parse_witness(witness_token)?)
            }
        } else if obj.contains_property("invocation") || obj.contains_property("verification") {
            Some(parse_witness(token)?)
        } else {
            None
        };
        optional_witnesses.push(witness);
    }

    let witnesses = if optional_witnesses.iter().any(Option::is_some) {
        optional_witnesses
            .into_iter()
            .map(|w| w.unwrap_or_else(Witness::empty))
            .collect()
    } else {
        Vec::new()
    };

    Ok(SignersAndWitnesses::new(signers, witnesses))
}

fn parse_signer(token: &JToken, ctx: &ConversionContext) -> Result<Signer, RpcException> {
    let obj = expect_object(token)?;

    let account_token = obj
        .get("account")
        .ok_or_else(|| invalid_params("Signer is missing 'account' field"))?;
    let account_text = expect_string(account_token, "Signer 'account' must be a string")?;
    let account = *parse_address(&account_text, ctx.address_version)?.script_hash();

    let scopes_token = obj
        .get("scopes")
        .ok_or_else(|| invalid_params("Signer is missing 'scopes' field"))?;
    let scopes = parse_witness_scope_token(scopes_token)?;

    let mut signer = Signer {
        account,
        scopes,
        allowed_contracts: Vec::new(),
        allowed_groups: Vec::new(),
        rules: Vec::new(),
    };

    if scopes.contains(WitnessScope::CUSTOM_CONTRACTS)
        && let Some(contracts_token) = obj.get("allowedcontracts")
    {
        let array = expect_array(contracts_token)?;
        if array.count() > MAX_SIGNER_SUBITEMS {
            return Err(invalid_params("Too many allowed contracts"));
        }
        signer.allowed_contracts = array
            .children()
            .iter()
            .map(|item| {
                let contract = item
                    .as_ref()
                    .ok_or_else(|| invalid_params("Null contract entry"))?;
                let text = expect_string(contract, "Allowed contract entries must be strings")?;
                parse_uint160(&text)
            })
            .collect::<Result<Vec<_>, _>>()?;
    }

    if scopes.contains(WitnessScope::CUSTOM_GROUPS)
        && let Some(groups_token) = obj.get("allowedgroups")
    {
        let array = expect_array(groups_token)?;
        if array.count() > MAX_SIGNER_SUBITEMS {
            return Err(invalid_params("Too many allowed groups"));
        }
        signer.allowed_groups = array
            .children()
            .iter()
            .map(|item| {
                let group = item
                    .as_ref()
                    .ok_or_else(|| invalid_params("Null group entry"))?;
                let text = expect_string(group, "Allowed group entries must be strings")?;
                let bytes = parse_group_bytes(&text).map_err(invalid_params)?;
                ECPoint::new(ECCurve::Secp256r1, bytes)
                    .map_err(|e| invalid_params(format!("Invalid ECPoint: {e}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
    }

    if scopes.contains(WitnessScope::WITNESS_RULES)
        && let Some(rules_token) = obj.get("rules")
    {
        let array = expect_array(rules_token)?;
        if array.count() > MAX_SIGNER_SUBITEMS {
            return Err(invalid_params("Too many witness rules"));
        }
        signer.rules = array
            .children()
            .iter()
            .map(|item| -> Result<WitnessRule, RpcException> {
                let value = item
                    .as_ref()
                    .ok_or_else(|| invalid_params("Null witness rule"))?;
                let json = jtoken_to_serde(value);
                let mut rule = WitnessRule::from_json(&json)
                    .map_err(|e| invalid_params(format!("Invalid witness rule: {e}")))?;
                normalize_witness_condition_groups(&mut rule.condition)?;
                Ok(rule)
            })
            .collect::<Result<Vec<_>, _>>()?;
    }

    Ok(signer)
}

fn normalize_witness_condition_groups(
    condition: &mut WitnessCondition,
) -> Result<(), RpcException> {
    let mut stack = vec![condition];
    while let Some(current) = stack.pop() {
        match current {
            WitnessCondition::Group { group } | WitnessCondition::CalledByGroup { group } => {
                let point = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, group)
                    .map_err(|e| invalid_params(format!("Invalid group ECPoint: {e}")))?;
                *group = point
                    .encode_point(true)
                    .map_err(|e| invalid_params(format!("Invalid group ECPoint: {e}")))?;
            }
            WitnessCondition::Not { condition } => {
                stack.push(condition);
            }
            WitnessCondition::And { conditions } | WitnessCondition::Or { conditions } => {
                stack.extend(conditions.iter_mut());
            }
            WitnessCondition::Boolean { .. }
            | WitnessCondition::CalledByEntry
            | WitnessCondition::CalledByContract { .. }
            | WitnessCondition::ScriptHash { .. } => {}
        }
    }
    Ok(())
}

const MAX_WITNESS_INVOCATION_SCRIPT: usize = 1024;
const MAX_WITNESS_VERIFICATION_SCRIPT: usize = 1024;

fn parse_witness_script(
    obj: &neo_json::JObject,
    key: &str,
    type_err: &str,
    decode_err: &str,
    limit: usize,
    limit_err: &str,
) -> Result<Vec<u8>, RpcException> {
    obj.get(key)
        .map(|t| {
            let text = expect_string(t, type_err)?;
            let bytes = decode_trimmed_base64_text(&text, decode_err)?;
            if bytes.len() > limit {
                return Err(invalid_params(limit_err));
            }
            Ok(bytes)
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

fn parse_witness(token: &JToken) -> Result<Witness, RpcException> {
    let obj = expect_object(token)?;
    let invocation = parse_witness_script(
        obj,
        "invocation",
        "Invocation script must be a string",
        "Invalid invocation script",
        MAX_WITNESS_INVOCATION_SCRIPT,
        "Invocation script exceeds 1024 bytes",
    )?;
    let verification = parse_witness_script(
        obj,
        "verification",
        "Verification script must be a string",
        "Invalid verification script",
        MAX_WITNESS_VERIFICATION_SCRIPT,
        "Verification script exceeds 1024 bytes",
    )?;
    Ok(Witness::new_with_scripts(invocation, verification))
}

fn parse_witness_scope_token(token: &JToken) -> Result<WitnessScope, RpcException> {
    match token {
        JToken::String(text) => parse_witness_scope(text),
        JToken::Number(number) => {
            if !number.is_finite() || number.fract() != 0.0 || *number < 0.0 || *number > 255.0 {
                return Err(invalid_params(format!("Invalid witness scope: {number}")));
            }
            let byte = *number as u8;
            WitnessScope::from_byte(byte).ok_or_else(|| {
                invalid_params(format!("Invalid witness scope combination: 0x{byte:02x}"))
            })
        }
        _ => Err(invalid_params(
            "Signer 'scopes' must be a string or integer",
        )),
    }
}

pub(super) fn parse_witness_scope(text: &str) -> Result<WitnessScope, RpcException> {
    let cleaned = text.replace(' ', "");
    if cleaned.is_empty() {
        return Ok(WitnessScope::NONE);
    }
    if cleaned.bytes().all(|b| b.is_ascii_digit()) {
        let byte = cleaned
            .parse::<u8>()
            .map_err(|_| invalid_params(format!("Invalid witness scope: {text}")))?;
        return WitnessScope::from_byte(byte)
            .ok_or_else(|| invalid_params(format!("Invalid witness scope combination: {text}")));
    }

    let mut value: u8 = 0;
    for part in cleaned.split(['|', ',']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let flag = match part {
            "None" => 0x00,
            "CalledByEntry" => WitnessScope::CALLED_BY_ENTRY.bits(),
            "CustomContracts" => WitnessScope::CUSTOM_CONTRACTS.bits(),
            "CustomGroups" => WitnessScope::CUSTOM_GROUPS.bits(),
            "WitnessRules" => WitnessScope::WITNESS_RULES.bits(),
            "Global" => WitnessScope::GLOBAL.bits(),
            other => return Err(invalid_params(format!("Unknown witness scope: {other}"))),
        };

        if flag == WitnessScope::GLOBAL.bits() && value != 0 {
            return Err(invalid_params(
                "Global scope cannot be combined with other scopes",
            ));
        }
        value |= flag;
    }

    WitnessScope::from_byte(value)
        .ok_or_else(|| invalid_params(format!("Invalid witness scope combination: {text}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::UInt160;
    use serde_json::json;

    #[test]
    fn parse_signers_and_witnesses_pads_omitted_witnesses_with_empty() {
        let addr = UInt160::from_bytes(&[0x11; 20]).unwrap().to_string();
        let addr2 = UInt160::from_bytes(&[0x22; 20]).unwrap().to_string();
        let value = json!([
            { "account": addr, "scopes": "CalledByEntry" },
            { "account": addr2, "scopes": "None", "invocation": "AAEC", "verification": "AwQ=" }
        ]);
        let jtoken: JToken = serde_json::from_value(value).unwrap();
        let ctx = ConversionContext::new(0x35);
        let parsed = parse_signers_and_witnesses(&jtoken, &ctx).expect("parse signers");
        assert_eq!(parsed.signers().len(), 2);
        assert_eq!(parsed.witnesses().len(), 2);
        assert!(parsed.witnesses()[0].invocation_script().is_empty());
        assert!(parsed.witnesses()[0].verification_script().is_empty());
        assert_eq!(
            parsed.witnesses()[1].invocation_script(),
            &[0x00, 0x01, 0x02]
        );
        assert_eq!(parsed.witnesses()[1].verification_script(), &[0x03, 0x04]);
    }

    #[test]
    fn parse_signer_accepts_numeric_witness_scope_and_rejects_invalid() {
        let addr = UInt160::from_bytes(&[0x11; 20]).unwrap().to_string();
        let ctx = ConversionContext::new(0x35);

        for (raw_scope, expected) in [
            (0, WitnessScope::NONE),
            (1, WitnessScope::CALLED_BY_ENTRY),
            (
                17,
                WitnessScope::CALLED_BY_ENTRY | WitnessScope::CUSTOM_CONTRACTS,
            ),
            (128, WitnessScope::GLOBAL),
        ] {
            let value = json!([{ "account": addr, "scopes": raw_scope }]);
            let jtoken: JToken = serde_json::from_value(value).unwrap();
            let parsed = parse_signers_and_witnesses(&jtoken, &ctx).expect("valid numeric scope");
            assert_eq!(parsed.signers()[0].scopes, expected);
        }

        // Global (0x80) cannot be combined with CalledByEntry (0x01) -> 129.
        for bad_scope in [json!(129), json!(256), json!(-1), json!(1.5), json!(0x02)] {
            let value = json!([{ "account": addr, "scopes": bad_scope }]);
            let jtoken: JToken = serde_json::from_value(value).unwrap();
            let err =
                parse_signers_and_witnesses(&jtoken, &ctx).expect_err("invalid numeric scope");
            assert_eq!(err.code(), -32602);
        }

        // Stringified numeric scopes match C# Enum.TryParse<WitnessScope>.
        for (raw_scope, expected) in [
            ("0", WitnessScope::NONE),
            ("1", WitnessScope::CALLED_BY_ENTRY),
            ("128", WitnessScope::GLOBAL),
        ] {
            let value = json!([{ "account": addr, "scopes": raw_scope }]);
            let jtoken: JToken = serde_json::from_value(value).unwrap();
            let parsed =
                parse_signers_and_witnesses(&jtoken, &ctx).expect("valid numeric string scope");
            assert_eq!(parsed.signers()[0].scopes, expected);
        }

        let oversized_script = neo_cryptography::Base64::encode(vec![0u8; 1025]);
        for field in ["invocation", "verification"] {
            let value = json!([{
                "account": addr,
                "scopes": "None",
                field: oversized_script,
            }]);
            let jtoken: JToken = serde_json::from_value(value).unwrap();
            let err = parse_signers_and_witnesses(&jtoken, &ctx)
                .expect_err("oversized witness script must be rejected");
            assert_eq!(err.code(), -32602);
        }

        // Off-curve WitnessRule Group / CalledByGroup must be rejected with -32602.
        let off_curve_hex = format!("02{}", "ff".repeat(32));
        for cond_type in ["Group", "CalledByGroup"] {
            let value = json!([{
                "account": addr,
                "scopes": "WitnessRules",
                "rules": [{
                    "action": "Allow",
                    "condition": {
                        "type": cond_type,
                        "group": off_curve_hex,
                    }
                }]
            }]);
            let jtoken: JToken = serde_json::from_value(value).unwrap();
            let err = parse_signers_and_witnesses(&jtoken, &ctx)
                .expect_err("off-curve witness rule group must fail");
            assert_eq!(err.code(), -32602);
        }

        // Valid 65-byte uncompressed secp256r1 Group key must be compressed to 33 bytes.
        let priv_key = [0x07u8; 32];
        let compressed = neo_cryptography::Secp256r1Crypto::derive_public_key(&priv_key).unwrap();
        let uncompressed = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &compressed)
            .unwrap()
            .encode_point(false)
            .unwrap();
        let uncompressed_hex = neo_cryptography::Hex::encode(&uncompressed);
        let value = json!([{
            "account": addr,
            "scopes": "WitnessRules",
            "rules": [{
                "action": "Allow",
                "condition": {
                    "type": "And",
                    "expressions": [{
                        "type": "CalledByGroup",
                        "group": uncompressed_hex,
                    }]
                }
            }]
        }]);
        let jtoken: JToken = serde_json::from_value(value).unwrap();
        let parsed = parse_signers_and_witnesses(&jtoken, &ctx).expect("valid uncompressed group");
        let neo_primitives::witness_rule::WitnessCondition::And { conditions } =
            &parsed.signers()[0].rules[0].condition
        else {
            panic!("expected And condition");
        };
        let neo_primitives::witness_rule::WitnessCondition::CalledByGroup { group } =
            &conditions[0]
        else {
            panic!("expected CalledByGroup condition");
        };
        assert_eq!(group.as_slice(), compressed.as_slice());
    }
}
