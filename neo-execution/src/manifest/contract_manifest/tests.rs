mod manifest_strict_parse_tests {
    use super::super::*;

    fn minimal_valid_manifest() -> serde_json::Value {
        serde_json::json!({
            "name": "Sample",
            "groups": [],
            "features": {},
            "supportedstandards": [],
            "abi": {
                "methods": [{
                    "name": "main",
                    "parameters": [],
                    "returntype": "Void",
                    "offset": 0,
                    "safe": true
                }],
                "events": []
            },
            "permissions": [{"contract": "*", "methods": "*"}],
            "trusts": "*",
            "extra": null
        })
    }

    #[test]
    fn parse_rejects_missing_features_trusts_or_invalid_extra_and_descriptors() {
        let valid = minimal_valid_manifest().to_string();
        ContractManifest::parse_bytes(valid.as_bytes()).expect("valid minimal manifest parses");

        // Missing required fields (`features`, `trusts`, `abi`, `name`).
        for key in ["features", "trusts", "abi", "name"] {
            let mut m = minimal_valid_manifest();
            m.as_object_mut().unwrap().remove(key);
            assert!(
                ContractManifest::parse_bytes(m.to_string().as_bytes()).is_err(),
                "missing '{key}' must be rejected"
            );
        }

        // Non-object extra (`"str"` or `[1]`) must be rejected.
        for bad_extra in [serde_json::json!("bad"), serde_json::json!([1])] {
            let mut m = minimal_valid_manifest();
            m["extra"] = bad_extra;
            assert!(ContractManifest::parse_bytes(m.to_string().as_bytes()).is_err());
        }

        // Null groups / supportedstandards / permissions / events coalesce to empty.
        let mut coalesced = minimal_valid_manifest();
        coalesced["groups"] = serde_json::Value::Null;
        coalesced["supportedstandards"] = serde_json::Value::Null;
        coalesced["permissions"] = serde_json::Value::Null;
        coalesced["abi"]["events"] = serde_json::Value::Null;
        let parsed = ContractManifest::parse_bytes(coalesced.to_string().as_bytes())
            .expect("nullable arrays coalesce to empty");
        assert!(parsed.groups.is_empty());
        assert!(parsed.supported_standards.is_empty());
        assert!(parsed.permissions.is_empty());
        assert!(parsed.abi.events.is_empty());

        // Descriptor: 40-char bare hex (no 0x prefix) rejected, 0X prefix accepted, malformed ABI method rejected.
        let mut bare_hex = minimal_valid_manifest();
        bare_hex["trusts"] = serde_json::json!(["0102030405060708090a0b0c0d0e0f1011121314"]);
        assert!(ContractManifest::parse_bytes(bare_hex.to_string().as_bytes()).is_err());

        let mut upper_0x = minimal_valid_manifest();
        upper_0x["trusts"] = serde_json::json!(["0X0102030405060708090a0b0c0d0e0f1011121314"]);
        assert!(ContractManifest::parse_bytes(upper_0x.to_string().as_bytes()).is_ok());

        // Oversized raw bytes > 65535 rejected even if valid JSON shape.
        let big = vec![b' '; MAX_MANIFEST_LENGTH + 1];
        assert!(ContractManifest::parse_bytes(&big).is_err());

        // Invalid method inside abi.methods must NOT be silently dropped via filter_map.
        let mut two_methods = minimal_valid_manifest();
        two_methods["abi"]["methods"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"name": "broken", "offset": -5}));
        assert!(ContractManifest::parse_bytes(two_methods.to_string().as_bytes()).is_err());
    }
}

mod manifest_permission_duplicate_tests {
    use super::super::*;
    use crate::ContractMethodDescriptor;
    use neo_primitives::{ContractParameterType, UInt160};

    fn hash(seed: u8) -> UInt160 {
        UInt160::from_bytes(&[seed; 20]).expect("hash")
    }

    fn for_contract(seed: u8, method: &str) -> ContractPermission {
        ContractPermission::for_contract(
            hash(seed),
            WildCardContainer::create(vec![method.to_string()]),
        )
    }

    fn trusted(seed: u8) -> ContractPermissionDescriptor {
        ContractPermissionDescriptor::create_hash(hash(seed))
    }

    fn sample(name: &str) -> ContractManifest {
        let mut manifest = ContractManifest::new(name.to_string());
        manifest.abi.methods = vec![
            ContractMethodDescriptor::new(
                "get".to_string(),
                Vec::new(),
                ContractParameterType::Void,
                0,
                false,
            )
            .expect("method descriptor"),
        ];
        manifest
    }

    fn both_modes() -> [fn(&ContractManifest) -> Result<()>; 2] {
        [
            ContractManifest::validate,
            ContractManifest::validate_with_legacy_permission_descriptors,
        ]
    }

    /// Mainnet's first contract deployment (tx 0x931d69ae...198fbc) lists
    /// several concrete contracts. Rejecting it made the node state diverge
    /// from the chain and broke the fast sync at block 238,720.
    #[test]
    fn several_concrete_contracts_are_not_duplicates() {
        let mut manifest = sample("CommitteeInfoContract");
        manifest.permissions = (1..=4u8).map(|seed| for_contract(seed, "update")).collect();
        manifest.trusts = WildCardContainer::create(vec![trusted(5), trusted(6)]);

        for validate in both_modes() {
            validate(&manifest).expect("distinct contracts and trusts are not duplicates");
        }
    }

    #[test]
    fn repeated_descriptor_is_rejected_in_both_modes() {
        let repeated_permission = [for_contract(1, "update"), for_contract(1, "update")];
        let wildcard = ContractPermission::default_wildcard();

        for validate in both_modes() {
            let mut manifest = sample("sample");
            manifest.permissions = repeated_permission.to_vec();
            assert!(validate(&manifest).is_err(), "repeated contract");

            manifest.permissions = vec![wildcard.clone(), wildcard.clone()];
            assert!(validate(&manifest).is_err(), "repeated wildcard");

            manifest.trusts = WildCardContainer::create(vec![trusted(1), trusted(1)]);
            assert!(validate(&manifest).is_err(), "repeated trust");

            manifest.permissions = vec![wildcard.clone(), for_contract(1, "update")];
            manifest.trusts =
                WildCardContainer::create(vec![ContractPermissionDescriptor::Wildcard, trusted(1)]);
            validate(&manifest).expect("wildcard and concrete descriptor differ");
        }
    }
}

mod manifest_extra_escape_tests {
    use super::super::*;
    use neo_primitives::UInt160;
    use neo_vm::Interoperable;
    use neo_vm::StackValue;

    /// Bug #10 regression — manifest `extra` JSON must use C# JavaScriptEncoder.Default
    /// escape semantics. serde_json's minimal RFC-8259 escape set produces wrong bytes
    /// for `&`, `<`, `>`, `'`, `+`, `` ` ``, and all non-ASCII. Block 1,208,916 deploy
    /// of "Three Orange Hearts" NEP-11 had `&` in the description; serde_json kept it
    /// literal, C# escaped it to `&`, state roots diverged from that block onward.
    #[test]
    fn extra_with_ampersand_uses_csharp_escape() {
        let m = ContractManifest {
            extra: Some(serde_json::json!({
                "description": "NEO, GAS, & FLM on Neo N3"
            })),
            ..Default::default()
        };
        let stack = m.to_stack_item().expect("to_stack_item");
        let StackItem::Struct(s) = stack else {
            panic!("expected Struct")
        };
        let items = s.items();
        // extra is the last (8th) field per to_stack_item layout.
        let extra_item = &items[7];
        let extra_bytes = extra_item.as_bytes().expect("extra bytes");
        let extra_str = std::str::from_utf8(&extra_bytes).expect("utf-8");
        // Output must contain the escape sequence (6 ASCII chars: \, u, 0, 0, 2, 6)
        // and must NOT contain a literal `&`.
        assert!(
            extra_str.contains("\\u0026"),
            "expected `&` to be escaped as `\\u0026`, got: {extra_str}"
        );
        assert!(
            !extra_str.contains('&'),
            "raw `&` must NOT appear in C#-compatible output, got: {extra_str}"
        );
    }

    #[test]
    fn contract_manifest_projects_to_stack_value() {
        let mut manifest = ContractManifest::new("sample".to_string());
        manifest.supported_standards = vec!["NEP-17".to_string()];
        manifest.features.insert(
            "feature".to_string(),
            serde_json::json!({
                "description": "GAS & NEO"
            }),
        );
        manifest.extra = Some(serde_json::json!({
            "description": "NEO, GAS, & FLM on Neo N3"
        }));

        let value = manifest.to_stack_value();
        let StackValue::Struct(items) = value else {
            panic!("expected manifest Struct")
        };

        assert_eq!(items[0], StackValue::ByteString(b"sample".to_vec()));
        assert_eq!(items[1], StackValue::Array(Vec::new()));
        let StackValue::Map(features) = &items[2] else {
            panic!("expected features map")
        };
        assert_eq!(features.len(), 1);
        assert_eq!(features[0].0, StackValue::ByteString(b"feature".to_vec()));
        let StackValue::ByteString(feature_bytes) = &features[0].1 else {
            panic!("expected feature ByteString")
        };
        let feature = std::str::from_utf8(feature_bytes).expect("feature utf8");
        assert!(
            feature.contains("\\u0026"),
            "feature values should use C# JSON escapes"
        );
        assert_eq!(
            items[3],
            StackValue::Array(vec![StackValue::ByteString(b"NEP-17".to_vec())])
        );
        assert_eq!(items[4], manifest.abi.to_stack_value());
        assert_eq!(
            items[5],
            StackValue::Array(vec![manifest.permissions[0].to_stack_value()])
        );
        assert_eq!(items[6], StackValue::Null);
        let StackValue::ByteString(extra_bytes) = &items[7] else {
            panic!("expected extra ByteString")
        };
        let extra = std::str::from_utf8(extra_bytes).expect("extra utf8");
        assert!(
            extra.contains("\\u0026"),
            "extra should use C# JSON escapes"
        );
    }

    #[test]
    fn contract_manifest_reads_stack_value() {
        let mut source = ContractManifest::new("sample".to_string());
        source.supported_standards = vec!["NEP-17".to_string()];
        source.extra = Some(serde_json::json!({"description": "ok"}));

        let mut decoded = ContractManifest::default();
        decoded
            .from_stack_value(source.to_stack_value())
            .expect("manifest from stack value");

        assert_eq!(decoded.name, source.name);
        assert_eq!(decoded.supported_standards, source.supported_standards);
        assert_eq!(decoded.abi, source.abi);
        assert_eq!(decoded.permissions, source.permissions);
        assert_eq!(decoded.trusts, source.trusts);
        assert_eq!(decoded.extra, source.extra);
    }

    #[test]
    fn contract_manifest_stack_item_projection_matches_stack_value_projection() {
        let mut manifest = ContractManifest::new("sample".to_string());
        manifest.supported_standards = vec!["NEP-17".to_string()];

        let expected = StackItem::try_from(manifest.to_stack_value()).unwrap();

        assert_eq!(manifest.to_stack_item().unwrap(), expected);
    }

    #[test]
    fn can_call_does_not_treat_trusts_as_outgoing_permission() {
        let mut caller = ContractManifest::new("caller".to_string());
        caller.permissions.clear();
        caller.trusts = WildCardContainer::Wildcard;

        let target = ContractManifest::new("target".to_string());
        let target_hash = UInt160::from([0x22; 20]);
        assert!(!caller.can_call(&target, &target_hash, "transfer"));

        caller.trusts = WildCardContainer::List(vec![
            crate::manifest::ContractPermissionDescriptor::create_hash(target_hash),
        ]);
        assert!(!caller.can_call(&target, &target_hash, "transfer"));
    }

    #[test]
    fn manifest_serializable_preserves_empty_trusts_vs_wildcard() {
        let mut empty_trusts = ContractManifest::new("empty_trusts".to_string());
        empty_trusts.trusts = WildCardContainer::List(Vec::new());

        let mut writer = BinaryWriter::new();
        <ContractManifest as Serializable>::serialize(&empty_trusts, &mut writer).unwrap();
        let encoded = writer.to_bytes();
        assert_eq!(encoded.len(), empty_trusts.size());

        let mut reader = MemoryReader::new(&encoded);
        let decoded = <ContractManifest as Serializable>::deserialize(&mut reader).unwrap();
        assert_eq!(decoded.trusts, WildCardContainer::List(Vec::new()));

        let mut wildcard = ContractManifest::new("wildcard".to_string());
        wildcard.trusts = WildCardContainer::Wildcard;
        let mut writer2 = BinaryWriter::new();
        <ContractManifest as Serializable>::serialize(&wildcard, &mut writer2).unwrap();
        let encoded2 = writer2.to_bytes();
        assert_eq!(encoded2.len(), wildcard.size());

        let mut reader2 = MemoryReader::new(&encoded2);
        let decoded2 = <ContractManifest as Serializable>::deserialize(&mut reader2).unwrap();
        assert_eq!(decoded2.trusts, WildCardContainer::Wildcard);
    }

    #[test]
    fn manifest_extra_number_serialization_matches_csharp_double_format() {
        let raw = r#"{"name":"Sample","groups":[],"features":{},"supportedstandards":[],"abi":{"methods":[{"name":"main","parameters":[],"returntype":"Void","offset":0,"safe":true}],"events":[]},"permissions":[{"contract":"*","methods":"*"}],"trusts":"*","extra":{"a":9223372036854775808,"b":100000000000000000,"c":-0,"d":0.00001,"e":1e20}}"#;
        let manifest = ContractManifest::parse_bytes(raw.as_bytes()).expect("parse manifest");
        let StackValue::Struct(items) = manifest.to_stack_value() else {
            panic!("expected struct");
        };
        let extra_bytes = items[7].to_byte_string_bytes().expect("extra bytestring");
        let extra_str = std::str::from_utf8(&extra_bytes).expect("utf8");
        assert_eq!(
            extra_str,
            r#"{"a":9.223372036854776E+18,"b":1E+17,"c":-0,"d":1E-05,"e":1E+20}"#
        );
    }

    #[test]
    fn legacy_hash_collision_rejected_pre_huyao() {
        let mut first_bytes = [0u8; 20];
        first_bytes[0..8].copy_from_slice(&0x0000_0000_0000_0001u64.to_le_bytes());
        let first = UInt160::from(first_bytes);

        let mut second_bytes = [0u8; 20];
        second_bytes[0..8].copy_from_slice(&0x0000_0001_0000_0000u64.to_le_bytes());
        let second = UInt160::from(second_bytes);

        let third = UInt160::from([0x22; 20]);

        let raw_method = crate::manifest::ContractMethodDescriptor {
            name: "main".to_string(),
            parameters: Vec::new(),
            return_type: neo_primitives::ContractParameterType::Void,
            offset: 0,
            safe: true,
        };

        let perm = |h| crate::manifest::ContractPermission {
            contract: crate::manifest::ContractPermissionDescriptor::create_hash(h),
            methods: WildCardContainer::Wildcard,
        };

        let mut perm_manifest = ContractManifest::new("LegacyPerm".to_string());
        perm_manifest.abi.methods = vec![raw_method.clone()];
        perm_manifest.permissions = vec![perm(first), perm(second)];
        perm_manifest.trusts = WildCardContainer::List(Vec::new());
        assert!(perm_manifest.validate().is_ok());
        assert!(
            perm_manifest
                .validate_with_legacy_permission_descriptors()
                .is_err()
        );

        let mut trust_manifest = ContractManifest::new("LegacyTrust".to_string());
        trust_manifest.abi.methods = vec![raw_method.clone()];
        trust_manifest.permissions = Vec::new();
        trust_manifest.trusts = WildCardContainer::List(vec![
            crate::manifest::ContractPermissionDescriptor::create_hash(first),
            crate::manifest::ContractPermissionDescriptor::create_hash(second),
        ]);
        assert!(trust_manifest.validate().is_ok());
        assert!(
            trust_manifest
                .validate_with_legacy_permission_descriptors()
                .is_err()
        );

        let mut ok_manifest = ContractManifest::new("LegacyOk".to_string());
        ok_manifest.abi.methods = vec![raw_method];
        ok_manifest.permissions = vec![perm(first), perm(third)];
        ok_manifest.trusts = WildCardContainer::List(vec![
            crate::manifest::ContractPermissionDescriptor::create_hash(first),
            crate::manifest::ContractPermissionDescriptor::create_hash(third),
        ]);
        assert!(ok_manifest.validate().is_ok());
        assert!(
            ok_manifest
                .validate_with_legacy_permission_descriptors()
                .is_ok()
        );
    }
}
