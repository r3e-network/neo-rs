// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License. See LICENSE file for details.

use neo_cryptography::{ECCurve, ECPoint, Hex};
use neo_primitives::codec::serializable::helper::{
    deserialize_array, deserialize_array_with, get_var_size_for_slice,
    get_var_size_serializable_slice, serialize_array, serialize_array_with,
};
use neo_primitives::codec::witness_rule::{WitnessCondition, WitnessRule, WitnessRuleAction};
use neo_primitives::codec::{
    BinaryWriter, IoError, IoResult, MemoryReader, Serializable, ValidateLength,
};
use neo_primitives::{UINT160_SIZE, UInt160, WitnessScope};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

const MAX_SUBITEMS: usize = 16;
/// Maximum number of allowed contracts, groups, or witness rules on a signer.
pub const MAX_SIGNER_SUBITEMS: usize = MAX_SUBITEMS;
const ECPOINT_COMPRESSED_SIZE: usize = 33;

/// Represents a signer of a transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signer {
    /// The account of the signer.
    pub account: UInt160,
    /// The scopes of the witness.
    pub scopes: WitnessScope,
    /// Contracts allowed when CustomContracts is set.
    pub allowed_contracts: Vec<UInt160>,
    /// Groups allowed when CustomGroups is set.
    pub allowed_groups: Vec<ECPoint>,
    /// Rules applied when WitnessRules is set.
    pub rules: Vec<WitnessRule>,
}

fn normalize_witness_condition_groups(condition: &mut WitnessCondition) -> Result<(), String> {
    let mut stack = vec![condition];
    while let Some(current) = stack.pop() {
        match current {
            WitnessCondition::Boolean { .. }
            | WitnessCondition::ScriptHash { .. }
            | WitnessCondition::CalledByEntry
            | WitnessCondition::CalledByContract { .. } => {}
            WitnessCondition::Not { condition } => stack.push(condition),
            WitnessCondition::And { conditions } | WitnessCondition::Or { conditions } => {
                stack.extend(conditions.iter_mut());
            }
            WitnessCondition::Group { group } | WitnessCondition::CalledByGroup { group } => {
                let point = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, group)
                    .map_err(|e| format!("Invalid secp256r1 group key: {e}"))?;
                let compressed = point
                    .encode_point(true)
                    .map_err(|e| format!("Invalid secp256r1 group key: {e}"))?;
                *group = compressed;
            }
        }
    }
    Ok(())
}

impl Signer {
    /// Creates a new signer.
    pub fn new(account: UInt160, scopes: WitnessScope) -> Self {
        Self {
            account,
            scopes,
            allowed_contracts: Vec::new(),
            allowed_groups: Vec::new(),
            rules: Vec::new(),
        }
    }
    /// Returns the witness scope.
    pub fn scopes(&self) -> WitnessScope {
        self.scopes
    }
    /// Expands scopes in the C# `GetAllRules` order: the scope-derived rules
    /// first, then the signer's own witness rules.
    pub fn get_all_rules(&self) -> Vec<WitnessRule> {
        let mut result = self.get_scope_rules();
        if self.scopes.contains(WitnessScope::WITNESS_RULES) {
            result.extend(self.rules.clone());
        }
        result
    }

    /// Converts the scopes of the signer except `WitnessScope::WITNESS_RULES`
    /// to witness rules (C# v3.11.2 `Signer.GetScopeRules`).
    pub fn get_scope_rules(&self) -> Vec<WitnessRule> {
        if self.scopes == WitnessScope::GLOBAL {
            return vec![WitnessRule::new(
                WitnessRuleAction::Allow,
                WitnessCondition::Boolean { value: true },
            )];
        }
        let mut result = Vec::with_capacity(4);
        if self.scopes.contains(WitnessScope::CALLED_BY_ENTRY) {
            result.push(WitnessRule::new(
                WitnessRuleAction::Allow,
                WitnessCondition::CalledByEntry,
            ));
        }
        if self.scopes.contains(WitnessScope::CUSTOM_CONTRACTS) {
            for hash in &self.allowed_contracts {
                result.push(WitnessRule::new(
                    WitnessRuleAction::Allow,
                    WitnessCondition::ScriptHash { hash: *hash },
                ));
            }
        }
        if self.scopes.contains(WitnessScope::CUSTOM_GROUPS) {
            for group in &self.allowed_groups {
                result.push(WitnessRule::new(
                    WitnessRuleAction::Allow,
                    WitnessCondition::Group {
                        group: group.to_bytes(),
                    },
                ));
            }
        }
        result
    }
    /// Converts the signer to a JSON object.
    pub fn to_json(&self) -> serde_json::Value {
        let mut json = serde_json::Map::new();
        json.insert(
            "account".to_string(),
            serde_json::json!(self.account.to_string()),
        );
        json.insert(
            "scopes".to_string(),
            serde_json::json!(self.scopes.to_string()),
        );
        if self.scopes.contains(WitnessScope::CUSTOM_CONTRACTS) {
            let contracts: Vec<_> = self
                .allowed_contracts
                .iter()
                .map(|c| serde_json::Value::String(c.to_string()))
                .collect();
            json.insert(
                "allowedcontracts".to_string(),
                serde_json::Value::Array(contracts),
            );
        }
        if self.scopes.contains(WitnessScope::CUSTOM_GROUPS) {
            let groups: Vec<_> = self
                .allowed_groups
                .iter()
                .map(|g| serde_json::Value::String(Hex::encode(g.as_bytes())))
                .collect();
            json.insert(
                "allowedgroups".to_string(),
                serde_json::Value::Array(groups),
            );
        }
        if self.scopes.contains(WitnessScope::WITNESS_RULES) {
            let rules: Vec<_> = self
                .rules
                .iter()
                .map(neo_primitives::codec::WitnessRule::to_json)
                .collect();
            json.insert("rules".to_string(), serde_json::Value::Array(rules));
        }
        serde_json::Value::Object(json)
    }
    /// Extracts a scope-gated JSON array field, enforcing the shared
    /// `MAX_SUBITEMS` bound and the canonical per-field error messages.
    fn json_scope_array<'a>(
        obj: &'a serde_json::Map<String, serde_json::Value>,
        field: &str,
        scope_name: &str,
        too_many: &str,
    ) -> Result<&'a Vec<serde_json::Value>, String> {
        let value = obj
            .get(field)
            .ok_or_else(|| format!("{field} must be provided when {scope_name} scope is set"))?;
        let array = value
            .as_array()
            .ok_or_else(|| format!("{field} must be an array"))?;
        if array.len() > MAX_SUBITEMS {
            return Err(too_many.to_string());
        }
        Ok(array)
    }

    /// Creates a signer from a JSON object.
    pub fn from_json(json: &serde_json::Value) -> Result<Self, String> {
        let obj = json
            .as_object()
            .ok_or_else(|| "Signer JSON must be an object".to_string())?;
        let account_str = obj
            .get("account")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Signer.account must be a string".to_string())?;
        let account =
            UInt160::from_str(account_str).map_err(|e| format!("Invalid signer account: {e}"))?;
        let scopes_str = obj
            .get("scopes")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Signer.scopes must be a string".to_string())?;
        let scopes = scopes_str
            .parse::<WitnessScope>()
            .map_err(|e| format!("Invalid witness scope: {e}"))?;
        let mut signer = Self::new(account, scopes);
        if scopes.contains(WitnessScope::CUSTOM_CONTRACTS) {
            let array = Self::json_scope_array(
                obj,
                "allowedcontracts",
                "CustomContracts",
                "Too many allowed contracts",
            )?;
            signer.allowed_contracts = array
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .ok_or_else(|| "allowedcontracts items must be strings".to_string())
                        .and_then(|s| {
                            UInt160::from_str(s)
                                .map_err(|e| format!("Invalid allowed contract hash: {e}"))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
        }
        if scopes.contains(WitnessScope::CUSTOM_GROUPS) {
            let array = Self::json_scope_array(
                obj,
                "allowedgroups",
                "CustomGroups",
                "Too many allowed groups",
            )?;
            signer.allowed_groups = array
                .iter()
                .map(|value| {
                    let text = value
                        .as_str()
                        .ok_or_else(|| "allowedgroups items must be strings".to_string())?;
                    let bytes = neo_primitives::witness_rule::parse_group_bytes(text)?;
                    ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &bytes)
                        .map_err(|e| format!("Invalid ECPoint: {e}"))
                })
                .collect::<Result<Vec<_>, _>>()?;
        }
        if scopes.contains(WitnessScope::WITNESS_RULES) {
            let array =
                Self::json_scope_array(obj, "rules", "WitnessRules", "Too many witness rules")?;
            signer.rules = array
                .iter()
                .map(|value| {
                    let mut rule = WitnessRule::from_json(value)
                        .map_err(|e| format!("Invalid witness rule: {e}"))?;
                    normalize_witness_condition_groups(&mut rule.condition)?;
                    Ok(rule)
                })
                .collect::<Result<Vec<_>, String>>()?;
        }
        Ok(signer)
    }
}

impl Serializable for Signer {
    fn size(&self) -> usize {
        let mut size = UINT160_SIZE + 1;
        if self.scopes.contains(WitnessScope::CUSTOM_CONTRACTS) {
            size += get_var_size_serializable_slice(&self.allowed_contracts);
        }
        if self.scopes.contains(WitnessScope::CUSTOM_GROUPS) {
            size += get_var_size_for_slice(&self.allowed_groups, |group| group.as_bytes().len());
        }
        if self.scopes.contains(WitnessScope::WITNESS_RULES) {
            size += get_var_size_serializable_slice(&self.rules);
        }
        size
    }
    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        writer.write_serializable(&self.account)?;
        writer.write_u8(self.scopes.bits())?;
        if self.scopes.contains(WitnessScope::CUSTOM_CONTRACTS) {
            self.allowed_contracts
                .validate_max_length(MAX_SUBITEMS, "Allowed contracts")?;
            serialize_array(&self.allowed_contracts, writer)?;
        }
        if self.scopes.contains(WitnessScope::CUSTOM_GROUPS) {
            self.allowed_groups
                .validate_max_length(MAX_SUBITEMS, "Allowed groups")?;
            serialize_array_with(&self.allowed_groups, writer, |group, writer| {
                let encoded = group
                    .encode_point(true)
                    .map_err(|e| IoError::invalid_data(e.to_string()))?;
                if encoded.len() != 33 {
                    return Err(IoError::invalid_data("Group must be compressed"));
                }
                writer.write_bytes(&encoded)
            })?;
        }
        if self.scopes.contains(WitnessScope::WITNESS_RULES) {
            self.rules.validate_max_length(MAX_SUBITEMS, "Rules")?;
            serialize_array(&self.rules, writer)?;
        }
        Ok(())
    }
    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let account = <UInt160 as Serializable>::deserialize(reader)?;
        let scopes_byte = reader.read_u8()?;
        let scopes = WitnessScope::from_byte(scopes_byte)
            .ok_or_else(|| IoError::invalid_data("Invalid witness scope"))?;
        let mut allowed_contracts = Vec::new();
        let mut allowed_groups = Vec::new();
        let mut rules: Vec<WitnessRule> = Vec::new();
        let invalid_flags = !(WitnessScope::CALLED_BY_ENTRY
            | WitnessScope::CUSTOM_CONTRACTS
            | WitnessScope::CUSTOM_GROUPS
            | WitnessScope::WITNESS_RULES
            | WitnessScope::GLOBAL);
        if scopes.intersects(invalid_flags) {
            return Err(IoError::invalid_data("Invalid witness scope flags"));
        }
        if scopes.contains(WitnessScope::GLOBAL) && scopes != WitnessScope::GLOBAL {
            return Err(IoError::invalid_data(
                "Global scope cannot be combined with other scopes",
            ));
        }
        if scopes.contains(WitnessScope::CUSTOM_CONTRACTS) {
            allowed_contracts = deserialize_array(reader, MAX_SUBITEMS)?;
        }
        if scopes.contains(WitnessScope::CUSTOM_GROUPS) {
            allowed_groups = deserialize_array_with(reader, MAX_SUBITEMS, |reader| {
                let prefix = reader.peek()?;
                let encoded_len = match prefix {
                    0x02 | 0x03 => ECPOINT_COMPRESSED_SIZE,
                    0x04 => 65,
                    _ => {
                        return Err(IoError::invalid_data(
                            "Invalid ECPoint encoding prefix for custom group",
                        ));
                    }
                };
                let encoded = reader.read_bytes(encoded_len)?;
                ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &encoded)
                    .map_err(|e| IoError::invalid_data(e.to_string()))
            })?;
        }
        if scopes.contains(WitnessScope::WITNESS_RULES) {
            rules = deserialize_array(reader, MAX_SUBITEMS)?;
            for rule in &mut rules {
                normalize_witness_condition_groups(&mut rule.condition)
                    .map_err(IoError::invalid_data)?;
            }
        }
        Ok(Self {
            account,
            scopes,
            allowed_contracts,
            allowed_groups,
            rules,
        })
    }
}

impl std::hash::Hash for Signer {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.account, state);
        std::hash::Hash::hash(&self.scopes, state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signer_deserialize_rejects_global_combined_scope() {
        let mut data = vec![0u8; UINT160_SIZE];
        data.push((WitnessScope::GLOBAL | WitnessScope::CALLED_BY_ENTRY).bits());
        assert!(<Signer as Serializable>::deserialize(&mut MemoryReader::new(&data)).is_err());
    }
    #[test]
    fn signer_deserialize_rejects_too_many_allowed_contracts() {
        let mut writer = BinaryWriter::new();
        writer.write_serializable(&UInt160::zero()).unwrap();
        writer
            .write_u8(WitnessScope::CUSTOM_CONTRACTS.bits())
            .unwrap();
        writer.write_var_uint((MAX_SUBITEMS + 1) as u64).unwrap();
        for value in 0..=MAX_SUBITEMS {
            writer
                .write_serializable(&UInt160::from_bytes(&[value as u8; UINT160_SIZE]).unwrap())
                .unwrap();
        }
        assert!(
            <Signer as Serializable>::deserialize(&mut MemoryReader::new(writer.as_bytes()))
                .is_err()
        );
    }
    #[test]
    fn signer_deserialize_rejects_too_many_rules() {
        let mut writer = BinaryWriter::new();
        writer.write_serializable(&UInt160::zero()).unwrap();
        writer.write_u8(WitnessScope::WITNESS_RULES.bits()).unwrap();
        writer.write_var_uint((MAX_SUBITEMS + 1) as u64).unwrap();
        let rule = WitnessRule::new(
            WitnessRuleAction::Allow,
            WitnessCondition::Boolean { value: true },
        );
        for _ in 0..=MAX_SUBITEMS {
            writer.write_serializable(&rule).unwrap();
        }
        assert!(
            <Signer as Serializable>::deserialize(&mut MemoryReader::new(writer.as_bytes()))
                .is_err()
        );
    }

    #[test]
    fn signer_rejects_secp256k1_group_in_json_and_witness_rules() {
        // Compressed secp256k1 generator point (valid on K1, off-curve on secp256r1).
        let k1_hex = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        let k1_pk = Hex::decode(k1_hex).expect("hex");
        assert!(ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &k1_pk).is_err());

        let bad_allowed_group = serde_json::json!({
            "account": UInt160::zero().to_string(),
            "scopes": "CustomGroups",
            "allowedgroups": [k1_hex],
        });
        assert!(Signer::from_json(&bad_allowed_group).is_err());

        let mut bad_bytes = vec![0x02u8; 33];
        bad_bytes[1..].fill(0xFF);
        let bad_rule = WitnessRule::new(
            WitnessRuleAction::Allow,
            WitnessCondition::Group { group: bad_bytes },
        );
        let mut writer = BinaryWriter::new();
        writer.write_serializable(&UInt160::zero()).unwrap();
        writer.write_u8(WitnessScope::WITNESS_RULES.bits()).unwrap();
        writer.write_var_uint(1).unwrap();
        writer.write_serializable(&bad_rule).unwrap();
        assert!(
            <Signer as Serializable>::deserialize(&mut MemoryReader::new(writer.as_bytes()))
                .is_err()
        );

        // Uncompressed 65-byte secp256r1 group in JSON is normalized to compressed 33 bytes
        // so binary serialization and contract_matches_group remain consistent.
        let r1_point = ECPoint::from_bytes_with_curve(
            ECCurve::Secp256r1,
            &neo_cryptography::Secp256r1Crypto::derive_public_key(&[1u8; 32]).unwrap(),
        )
        .unwrap();
        let uncompressed_hex = Hex::encode(r1_point.encode_point(false).unwrap());
        let expected_compressed = r1_point.encode_point(true).unwrap();
        let uncompressed_json = serde_json::json!({
            "account": UInt160::zero().to_string(),
            "scopes": "WitnessRules",
            "rules": [{
                "action": "Allow",
                "condition": {
                    "type": "CalledByGroup",
                    "group": uncompressed_hex,
                }
            }]
        });
        let parsed = Signer::from_json(&uncompressed_json).expect("uncompressed r1 group");
        assert_eq!(
            parsed.rules[0].condition,
            WitnessCondition::CalledByGroup {
                group: expected_compressed
            }
        );
        assert!(
            !neo_primitives::codec::SerializableExtensions::to_array(&parsed)
                .unwrap()
                .is_empty()
        );

        // Binary deserialization of CUSTOM_GROUPS and WITNESS_RULES must also accept 65-byte uncompressed ECPoints.
        let uncompressed = r1_point.encode_point(false).unwrap();
        let mut custom_writer = BinaryWriter::new();
        custom_writer.write_serializable(&UInt160::zero()).unwrap();
        custom_writer
            .write_u8((WitnessScope::CUSTOM_GROUPS | WitnessScope::WITNESS_RULES).bits())
            .unwrap();
        custom_writer.write_var_uint(1).unwrap();
        custom_writer.write_bytes(&uncompressed).unwrap();
        custom_writer.write_var_uint(1).unwrap();
        custom_writer
            .write_u8(neo_primitives::WitnessRuleAction::Allow.to_byte())
            .unwrap();
        custom_writer
            .write_u8(neo_primitives::WitnessConditionType::Group.to_byte())
            .unwrap();
        custom_writer.write_bytes(&uncompressed).unwrap();

        let deserialized =
            <Signer as Serializable>::deserialize(&mut MemoryReader::new(custom_writer.as_bytes()))
                .expect("binary Signer with 65-byte CUSTOM_GROUPS and Group condition");
        assert_eq!(deserialized.allowed_groups, vec![r1_point.clone()]);
        assert_eq!(
            deserialized.rules[0].condition,
            WitnessCondition::Group {
                group: r1_point.encode_point(true).unwrap()
            }
        );
    }

    #[test]
    fn signer_deserialize_rejects_off_curve_uncompressed_group_conditions() {
        let compressed =
            Hex::decode("02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70")
                .unwrap();
        let mut off_curve = vec![0x04];
        off_curve.extend_from_slice(&compressed[1..33]);
        off_curve.extend_from_slice(&[0u8; 32]); // (x, 0) is not on secp256r1

        for cond_type in [
            neo_primitives::WitnessConditionType::Group,
            neo_primitives::WitnessConditionType::CalledByGroup,
        ] {
            let mut writer = BinaryWriter::new();
            writer.write_serializable(&UInt160::zero()).unwrap();
            writer.write_u8(WitnessScope::WITNESS_RULES.bits()).unwrap();
            writer.write_var_uint(1).unwrap();
            writer
                .write_u8(neo_primitives::WitnessRuleAction::Allow.to_byte())
                .unwrap();
            writer.write_u8(cond_type.to_byte()).unwrap();
            writer.write_bytes(&off_curve).unwrap();
            assert!(
                <Signer as Serializable>::deserialize(&mut MemoryReader::new(writer.as_bytes()))
                    .is_err(),
                "{cond_type:?} must reject off-curve uncompressed point"
            );
        }
    }

    #[test]
    fn signer_from_json_rejects_off_curve_and_accepts_on_curve_uncompressed() {
        let compressed =
            Hex::decode("02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70")
                .unwrap();
        let on_curve = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &compressed).unwrap();
        let on_curve_uncomp = Hex::encode(on_curve.encode_point(false).unwrap());
        let mut off_curve = vec![0x04];
        off_curve.extend_from_slice(&compressed[1..33]);
        off_curve.extend_from_slice(&[0u8; 32]);
        let off_curve_hex = Hex::encode(&off_curve);

        let good_json = serde_json::json!({
            "account": UInt160::zero().to_string(),
            "scopes": "CustomGroups,WitnessRules",
            "allowedgroups": [on_curve_uncomp],
            "rules": [{
                "action": "Allow",
                "condition": { "type": "Group", "group": on_curve_uncomp }
            }]
        });
        let signer = Signer::from_json(&good_json).expect("on-curve uncompressed must pass");
        assert_eq!(signer.allowed_groups, vec![on_curve]);
        assert_eq!(
            signer.rules[0].condition,
            WitnessCondition::Group { group: compressed }
        );

        let bad_group = serde_json::json!({
            "account": UInt160::zero().to_string(),
            "scopes": "CustomGroups",
            "allowedgroups": [off_curve_hex]
        });
        assert!(Signer::from_json(&bad_group).is_err());

        for cond_type in ["Group", "CalledByGroup"] {
            let bad_rule = serde_json::json!({
                "account": UInt160::zero().to_string(),
                "scopes": "WitnessRules",
                "rules": [{
                    "action": "Allow",
                    "condition": { "type": cond_type, "group": off_curve_hex }
                }]
            });
            assert!(
                Signer::from_json(&bad_rule).is_err(),
                "{cond_type} must reject off-curve uncompressed point"
            );
        }
    }
}
