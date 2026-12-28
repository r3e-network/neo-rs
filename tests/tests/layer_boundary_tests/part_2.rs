use super::*;
use neo_cryptography::Hex;

#[test]
fn test_metadata_unknown_production_fails_closed_even_under_tools() {
    for name in [
        "neo-new-production",
        "unprefixed-production",
        "neo-config",
        "neo-telemetry",
    ] {
        let error = WorkspaceGraph::from_metadata(&fixture_metadata(vec![fixture_package(
            name,
            "tools/unknown",
        )]))
        .unwrap_err();
        assert!(error.contains("Unclassified workspace member"));
    }
}

#[test]
fn test_dev_only_edges_reject_normal_and_build_dependencies() {
    for &(from, to) in DEV_ONLY_EDGES {
        for kind in [Value::Null, serde_json::json!("build")] {
            let mut dependency = fixture_dependency(to, to);
            dependency["kind"] = kind;
            let graph = fixture_pair(from, to, dependency);
            let error = graph.validate_edges(ALLOWED_EDGES).unwrap_err();
            assert!(error.contains("Dev-only edge promoted"), "{error}");
        }
    }
}

#[test]
fn test_metadata_tool_identity_cannot_be_reused_as_a_production_exemption() {
    let error = WorkspaceGraph::from_metadata(&fixture_metadata(vec![fixture_package(
        "state-root-diff",
        "production/validation",
    )]))
    .unwrap_err();
    assert!(error.contains("Unclassified"));
    let mut tests = fixture_package("neo-tests", "tests");
    tests["publish"] = Value::Null;
    assert!(
        WorkspaceGraph::from_metadata(&fixture_metadata(vec![tests]))
            .unwrap_err()
            .contains("publish=false")
    );
}

#[test]
fn test_metadata_dependency_path_and_package_name_must_agree() {
    let dep = fixture_dependency("neo-cryptography", "neo-primitives");
    let mut vm = fixture_package("neo-vm", "neo-vm");
    vm["dependencies"] = serde_json::json!([dep]);
    let metadata = fixture_metadata(vec![
        vm,
        fixture_package("neo-cryptography", "neo-cryptography"),
        fixture_package("neo-primitives", "neo-primitives"),
    ]);
    assert!(
        WorkspaceGraph::from_metadata(&metadata)
            .unwrap_err()
            .contains("identity/path mismatch")
    );
    let mut missing_path = fixture_dependency("neo-cryptography", "neo-cryptography");
    missing_path["path"] = Value::Null;
    let mut vm = fixture_package("neo-vm", "neo-vm");
    vm["dependencies"] = serde_json::json!([missing_path]);
    assert!(
        WorkspaceGraph::from_metadata(&fixture_metadata(vec![
            vm,
            fixture_package("neo-cryptography", "neo-cryptography")
        ]))
        .is_err()
    );
}

#[test]
fn test_metadata_registry_dependencies_may_omit_path_but_local_paths_cannot() {
    let external = serde_json::json!({
        "name": "bitflags", "source": "registry+https://github.com/rust-lang/crates.io-index",
        "req": "^2.4", "kind": null, "rename": null, "optional": false,
        "uses_default_features": true, "features": [], "target": null, "registry": null
    });
    let mut package = fixture_package("neo-primitives", "neo-primitives");
    package["dependencies"] = serde_json::json!([external]);
    let graph = WorkspaceGraph::from_metadata(&fixture_metadata(vec![package.clone()])).unwrap();
    assert!(graph.edges.is_empty());
    graph.validate_edges(ALLOWED_EDGES).unwrap();
    package["dependencies"][0]["source"] = Value::Null;
    assert!(WorkspaceGraph::from_metadata(&fixture_metadata(vec![package])).is_err());
}

#[test]
fn test_metadata_invalid_or_incomplete_declarations_fail_closed() {
    let base = fixture_dependency("neo-cryptography", "neo-cryptography");
    for field in ["name", "rename", "kind", "optional", "target", "source"] {
        let mut dep = base.clone();
        dep.as_object_mut().unwrap().remove(field);
        let mut package = fixture_package("neo-vm", "neo-vm");
        package["dependencies"] = serde_json::json!([dep]);
        assert!(
            WorkspaceGraph::from_metadata(&fixture_metadata(vec![
                package,
                fixture_package("neo-cryptography", "neo-cryptography")
            ]))
            .is_err(),
            "Missing field accepted: {field}"
        );
    }
    let mut metadata = fixture_metadata(vec![fixture_package("neo-primitives", "neo-primitives")]);
    metadata["version"] = serde_json::json!(2);
    assert!(WorkspaceGraph::from_metadata(&metadata).is_err());
    assert!(WorkspaceGraph::from_metadata(&fixture_metadata(vec![])).is_err());
}

#[test]
fn test_metadata_member_ids_are_authoritative_and_missing_ids_fail() {
    let mut metadata = fixture_metadata(vec![fixture_package("neo-primitives", "types")]);
    metadata["packages"]
        .as_array_mut()
        .unwrap()
        .push(fixture_package("external-not-a-member", "external"));
    let graph = WorkspaceGraph::from_metadata(&metadata).unwrap();
    assert_eq!(graph.members.len(), 1);
    metadata["workspace_members"] = serde_json::json!(["missing-package-id"]);
    assert!(
        WorkspaceGraph::from_metadata(&metadata)
            .unwrap_err()
            .contains("Missing workspace package identity")
    );
}

#[test]
fn test_metadata_duplicate_id_name_or_manifest_fails_closed() {
    let package = fixture_package("neo-cryptography", "io");
    assert!(
        WorkspaceGraph::from_metadata(&fixture_metadata(vec![package.clone(), package])).is_err()
    );
    let mut second = fixture_package("neo-storage", "io");
    let first = fixture_package("neo-cryptography", "io");
    assert!(
        WorkspaceGraph::from_metadata(&fixture_metadata(vec![first.clone(), second.clone()]))
            .is_err()
    );
    second["manifest_path"] = serde_json::json!(fixture_root().join("storage/Cargo.toml"));
    second["name"] = serde_json::json!("neo-cryptography");
    assert!(WorkspaceGraph::from_metadata(&fixture_metadata(vec![first, second])).is_err());
}

#[test]
fn test_illegal_same_layer_edge_is_not_granted_by_layer_order() {
    let graph = fixture_pair(
        "neo-primitives",
        "neo-cryptography",
        fixture_dependency("neo-cryptography", "neo-cryptography"),
    );
    assert!(
        graph
            .validate_edges(ALLOWED_EDGES)
            .unwrap_err()
            .contains("Forbidden dependency")
    );
    let allowed = fixture_pair(
        "neo-cryptography",
        "neo-primitives",
        fixture_dependency("neo-primitives", "neo-primitives"),
    );
    allowed.validate_edges(ALLOWED_EDGES).unwrap();
}

#[test]
fn test_same_layer_cycle_fails_even_when_individual_edges_are_permitted() {
    let mut primitives = fixture_package("neo-primitives", "neo-primitives");
    let mut crypto = fixture_package("neo-cryptography", "neo-cryptography");
    primitives["dependencies"] =
        serde_json::json!([fixture_dependency("neo-cryptography", "neo-cryptography")]);
    let mut hidden = fixture_dependency("neo-primitives", "neo-primitives");
    hidden["rename"] = serde_json::json!("hidden_primitives");
    hidden["kind"] = serde_json::json!("build");
    hidden["optional"] = serde_json::json!(true);
    hidden["target"] = serde_json::json!("cfg(any())");
    crypto["dependencies"] = serde_json::json!([hidden]);
    let graph = WorkspaceGraph::from_metadata(&fixture_metadata(vec![primitives, crypto])).unwrap();
    let error = graph
        .validate_edges(&[
            ("neo-primitives", "neo-cryptography"),
            ("neo-cryptography", "neo-primitives"),
        ])
        .unwrap_err();
    assert!(error.contains("Circular dependency"));
    assert!(error.contains("neo-primitives") && error.contains("neo-cryptography"));
}

#[test]
fn test_execution_and_other_reverse_edges_fail() {
    let graph = fixture_pair(
        "neo-execution",
        "neo-vm",
        fixture_dependency("neo-vm", "neo-vm"),
    );
    graph.validate_edges(ALLOWED_EDGES).unwrap();
    for (from, to) in [
        ("neo-vm", "neo-execution"),
        ("neo-execution", "neo-consensus"),
        ("neo-protocol", "neo-wallets"),
        ("neo-wallets", "neo-system"),
        ("neo-wallets", "neo-consensus"),
        ("neo-execution", "neo-system"),
    ] {
        let graph = fixture_pair(from, to, fixture_dependency(to, to));
        assert!(
            graph.validate_edges(ALLOWED_EDGES).is_err(),
            "Reverse edge escaped: {from} -> {to}"
        );
    }
}

#[test]
fn test_production_cannot_depend_on_nonproduction_members() {
    let mut vm = fixture_package("neo-vm", "neo-vm");
    vm["dependencies"] = serde_json::json!([fixture_dependency("neo-tests", "tests")]);
    let graph = WorkspaceGraph::from_metadata(&fixture_metadata(vec![
        vm,
        fixture_package("neo-tests", "tests"),
    ]))
    .unwrap();
    assert!(graph.validate_edges(ALLOWED_EDGES).is_err());
}

#[test]
fn test_static_policy_is_acyclic() {
    let mut packages = BTreeMap::new();
    let mut pairs = BTreeSet::new();
    for &(from, to) in ALLOWED_EDGES {
        assert!(
            pairs.insert((from, to)),
            "Duplicate policy edge {from} -> {to}"
        );
        for name in [from, to] {
            packages
                .entry(name)
                .or_insert_with(|| fixture_package(name, name));
        }
        packages.get_mut(from).unwrap()["dependencies"]
            .as_array_mut()
            .unwrap()
            .push({
                let mut dependency = fixture_dependency(to, to);
                if DEV_ONLY_EDGES.contains(&(from, to)) {
                    dependency["kind"] = serde_json::json!("dev");
                }
                dependency
            });
    }
    // Keep the dev-only whitelist honest: every entry must be a real policy edge.
    for &(from, to) in DEV_ONLY_EDGES {
        assert!(
            pairs.contains(&(from, to)),
            "Stale dev-only edge {from} -> {to} is not an allowed edge"
        );
    }
    let graph =
        WorkspaceGraph::from_metadata(&fixture_metadata(packages.into_values().collect())).unwrap();
    graph.validate_edges(ALLOWED_EDGES).unwrap();
}

// ============================================================================
// Cross-Layer Type Compatibility Tests
// ============================================================================

#[test]
fn test_primitives_types_usable() {
    use neo_primitives::{UInt160, UInt256};

    let hash160 = UInt160::zero();
    let hash256 = UInt256::zero();

    assert_eq!(hash160.to_bytes().len(), 20);
    assert_eq!(hash256.to_bytes().len(), 32);

    // Verify hex encoding works via hex crate
    let hex160 = Hex::encode(hash160.to_bytes());
    let hex256 = Hex::encode(hash256.to_bytes());

    assert_eq!(hex160.len(), 40); // 20 bytes * 2
    assert_eq!(hex256.len(), 64); // 32 bytes * 2
}

#[test]
fn test_io_serialization_with_primitives() {
    use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
    use neo_primitives::{UInt160, UInt256};

    // Test UInt160 serialization roundtrip
    let original_160 = UInt160::from([0x01u8; 20]);
    let mut writer = BinaryWriter::new();
    original_160
        .serialize(&mut writer)
        .expect("serialize UInt160");
    let bytes = writer.to_bytes();

    let mut reader = MemoryReader::new(&bytes);
    let restored_160 = UInt160::deserialize(&mut reader).expect("deserialize UInt160");
    assert_eq!(original_160, restored_160);

    // Test UInt256 serialization roundtrip
    let original_256 = UInt256::from([0x02u8; 32]);
    let mut writer = BinaryWriter::new();
    original_256
        .serialize(&mut writer)
        .expect("serialize UInt256");
    let bytes = writer.to_bytes();

    let mut reader = MemoryReader::new(&bytes);
    let restored_256 = UInt256::deserialize(&mut reader).expect("deserialize UInt256");
    assert_eq!(original_256, restored_256);
}

#[test]
fn test_crypto_hash_functions() {
    use neo_cryptography::Crypto;
    use neo_primitives::UInt256;

    // Verify crypto operations produce correct-sized outputs
    let data = b"test data";
    let hash = Crypto::sha256(data);

    assert_eq!(hash.len(), 32);

    // Can convert to UInt256
    let hash_uint = UInt256::from_bytes(&hash).expect("convert to UInt256");
    assert_eq!(hash_uint.to_bytes(), hash);
}

#[test]
fn test_storage_key_builder() {
    use neo_storage::KeyBuilder;

    // Verify storage key building works
    // KeyBuilder::new(id, prefix, max_length)
    let mut builder = KeyBuilder::new(1, 0x01, 64);
    builder.add_byte(0x02);
    builder.add_byte(0x03);
    let key = builder.to_bytes();

    assert!(!key.is_empty());
}

#[test]
fn test_json_object_creation() {
    use serde_json::{Map, Value};

    let mut obj = Map::new();
    obj.insert("key".to_string(), Value::String("value".to_string()));
    obj.insert("number".to_string(), Value::from(42));

    assert!(obj.contains_key("key"));
    assert!(obj.contains_key("number"));
}
