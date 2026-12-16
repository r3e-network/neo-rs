#![allow(dead_code, unused_imports)]

use super::*;
use neo_cryptography::Hex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

#[test]
fn test_layer_0_has_no_neo_dependencies() {
    for name in ["neo-primitives", "neo-json"] {
        assert!(
            workspace_graph().dependencies(name).is_empty(),
            "Strict foundation {name} has internal dependencies"
        );
    }
}

#[test]
fn test_storage_only_depends_on_primitives_and_neutral_io() {
    let dependencies: BTreeSet<_> = workspace_graph()
        .dependencies("neo-storage")
        .into_iter()
        .collect();
    assert_eq!(
        dependencies,
        BTreeSet::from(["neo-primitives", "neo-codec"]),
        "neo-storage must keep exactly the reviewed primitive and neutral codec edges"
    );
}

#[test]
fn test_storage_to_io_is_an_exact_one_way_neutral_edge() {
    let graph = fixture_pair(
        "neo-storage",
        "neo-codec",
        fixture_dependency("neo-codec", "neo-codec"),
    );
    graph.validate_edges(ALLOWED_EDGES).unwrap();
    for (from, to) in [
        ("neo-codec", "neo-storage"),
        ("neo-storage", "neo-cryptography"),
        ("neo-storage", "neo-vm"),
    ] {
        let graph = fixture_pair(from, to, fixture_dependency(to, to));
        assert!(graph.validate_edges(ALLOWED_EDGES).is_err());
    }
}

#[test]
fn test_rocksdb_features_are_opt_in_at_the_storage_owner() {
    assert_eq!(
        manifest_assignment("neo-storage/Cargo.toml", "[features]", "default"),
        "[]"
    );
    assert_eq!(
        manifest_assignment("neo-storage/Cargo.toml", "[features]", "rocksdb"),
        "[\"dep:rocksdb\"]"
    );
    assert_eq!(
        manifest_assignment("tests/Cargo.toml", "[features]", "default"),
        "[]"
    );
    assert_eq!(
        manifest_assignment("neo-storage/Cargo.toml", "[dependencies]", "rocksdb"),
        "{ workspace = true, optional = true }"
    );
    assert_eq!(
        manifest_assignment("neo-node/Cargo.toml", "[features]", "full"),
        "[\"neo-storage/rocksdb\", \"mdbx\", \"neofs-sync\"]"
    );
    assert_eq!(
        manifest_assignment("neo-validator/Cargo.toml", "[features]", "rocksdb"),
        "[\"neo-storage/rocksdb\"]"
    );
    assert_eq!(
        manifest_assignment("neo-storage/Cargo.toml", "[dependencies]", "neo-codec"),
        "{ workspace = true }"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let relative = "neo-storage/src/persistence/providers/mod.rs";
    let source = std::fs::read_to_string(root.join(relative)).unwrap();
    let compact: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(|line| line.chars().filter(|c| !c.is_whitespace()))
        .collect();
    assert!(
        compact.contains("#[cfg(feature=\"rocksdb\")]pubmodrocksdb;"),
        "{relative}: provider module must be opt-in"
    );
    assert!(
        compact.contains("#[cfg(feature=\"rocksdb\")]pubuserocksdb::RocksDBStoreProvider;"),
        "{relative}: provider export must be opt-in"
    );
}

// Phase 9 (F14/F17): optional transports and non-protocol extensions stay behind
// explicit features. Default-on for the transports keeps existing consumers
// working; the native-contract extension stays opt-in so nothing can depend on
// it implicitly.
#[test]
fn test_optional_transports_and_extensions_are_feature_gated() {
    assert_eq!(
        manifest_assignment("neo-wallets/Cargo.toml", "[features]", "default"),
        "[\"remote\"]"
    );
    assert_eq!(
        manifest_assignment("neo-wallets/Cargo.toml", "[features]", "remote"),
        "[\"dep:reqwest\"]"
    );
    assert_eq!(
        manifest_assignment("neo-wallets/Cargo.toml", "[dependencies]", "reqwest"),
        "{ workspace = true, features = [\"rustls-tls\"], optional = true }"
    );
    assert_eq!(
        manifest_assignment("neo-tee/Cargo.toml", "[features]", "default"),
        "[\"integration\"]"
    );
    assert_eq!(
        manifest_assignment("neo-tee/Cargo.toml", "[features]", "integration"),
        "[\"dep:neo-wallets\", \"dep:neo-protocol\", \"dep:neo-smart-contract\"]"
    );
    for dependency in ["neo-wallets", "neo-protocol", "neo-smart-contract"] {
        assert_eq!(
            manifest_assignment("neo-tee/Cargo.toml", "[dependencies]", dependency),
            "{ workspace = true, optional = true }",
            "neo-tee must not require {dependency} outside the integration feature"
        );
    }
    assert_eq!(
        manifest_assignment("neo-native-contracts/Cargo.toml", "[features]", "default"),
        "[]"
    );
    assert_eq!(
        manifest_assignment(
            "neo-native-contracts/Cargo.toml",
            "[features]",
            "experimental"
        ),
        "[]"
    );
    // F14 neo-node: the RocksDB backend is owned by neo-storage, so the assembly
    // must not resurrect a direct edge on the crate itself.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let node = std::fs::read_to_string(root.join("neo-node/Cargo.toml")).unwrap();
    assert!(
        !node.contains("rocksdb ="),
        "neo-node/Cargo.toml: RocksDB is reached through neo-storage/rocksdb, not a direct dependency"
    );
}

#[test]
fn test_neo_codec_only_depends_on_primitives() {
    for dep in workspace_graph().dependencies("neo-codec") {
        assert_eq!(
            dep, "neo-primitives",
            "neo-codec has an unauthorized dependency"
        );
    }
}

#[test]
fn test_crypto_only_depends_on_layer_0() {
    for dep in workspace_graph().dependencies("neo-cryptography") {
        assert!(
            ["neo-primitives", "neo-codec"].contains(&dep),
            "neo-cryptography has an unauthorized dependency: {dep}"
        );
    }
}

#[test]
fn test_no_upward_dependencies() {
    // Preserves the original guard's intent, strengthened to explicit edges,
    // exact member classification, all declarations, and no missing-crate skips.
    workspace_graph().validate_edges(ALLOWED_EDGES).unwrap();
}

#[test]
fn test_no_circular_dependencies() {
    workspace_graph().validate_acyclic().unwrap();
}

#[test]
fn test_metadata_alias_uses_package_identity_not_dependency_key() {
    let mut dep = fixture_dependency("neo-codec", "nested/renamed-io-directory");
    dep["rename"] = serde_json::json!("neo_codec");
    let mut vm = fixture_package("neo-vm", "execution/runtime");
    vm["dependencies"] = serde_json::json!([dep]);
    let graph = WorkspaceGraph::from_metadata(&fixture_metadata(vec![
        vm,
        fixture_package("neo-codec", "nested/renamed-io-directory"),
    ]))
    .unwrap();
    assert_eq!(graph.dependencies("neo-vm"), ["neo-codec"]);
    assert_eq!(graph.edges[0].alias, "neo_codec");
    graph.validate_edges(ALLOWED_EDGES).unwrap();
    let mut illegal = fixture_dependency("neo-node", "neo-node");
    illegal["rename"] = serde_json::json!("innocent_alias");
    let graph = fixture_pair("neo-vm", "neo-node", illegal);
    assert!(
        graph
            .validate_edges(ALLOWED_EDGES)
            .unwrap_err()
            .contains("innocent_alias")
    );
}

#[test]
fn test_metadata_normal_dependency_is_checked() {
    let graph = fixture_pair(
        "neo-storage",
        "neo-vm",
        fixture_dependency("neo-vm", "neo-vm"),
    );
    assert_eq!(graph.edges.len(), 1);
    assert!(
        graph
            .validate_edges(ALLOWED_EDGES)
            .unwrap_err()
            .contains("kind normal")
    );
}

#[test]
fn test_metadata_build_dependency_is_checked() {
    let mut dep = fixture_dependency("neo-node", "neo-node");
    dep["kind"] = serde_json::json!("build");
    let graph = fixture_pair("neo-vm", "neo-node", dep);
    assert!(
        graph
            .validate_edges(ALLOWED_EDGES)
            .unwrap_err()
            .contains("kind build")
    );
}

#[test]
fn test_metadata_target_dependency_is_checked_without_host_filtering() {
    let mut dep = fixture_dependency("neo-node", "neo-node");
    dep["target"] = serde_json::json!("cfg(target_os = \"fixture-non-host\")");
    let graph = fixture_pair("neo-storage", "neo-node", dep);
    assert!(
        graph
            .validate_edges(ALLOWED_EDGES)
            .unwrap_err()
            .contains("fixture-non-host")
    );
}

#[test]
fn test_metadata_disabled_optional_dependency_is_checked_without_resolve() {
    let mut dep = fixture_dependency("neo-node", "neo-node");
    dep["optional"] = serde_json::json!(true);
    let graph = fixture_pair("neo-vm", "neo-node", dep);
    assert!(
        graph
            .validate_edges(ALLOWED_EDGES)
            .unwrap_err()
            .contains("optional true")
    );
}

#[test]
fn test_metadata_dev_dependency_cannot_hide_a_production_reverse_edge() {
    let mut dep = fixture_dependency("neo-vm", "neo-vm");
    dep["kind"] = serde_json::json!("dev");
    let graph = fixture_pair("neo-storage", "neo-vm", dep);
    assert!(
        graph
            .validate_edges(ALLOWED_EDGES)
            .unwrap_err()
            .contains("kind dev")
    );
}

#[test]
fn test_metadata_combined_alias_build_optional_target_declaration_is_retained() {
    let mut dep = fixture_dependency("neo-node", "neo-node");
    dep["rename"] = serde_json::json!("hidden_node");
    dep["kind"] = serde_json::json!("build");
    dep["optional"] = serde_json::json!(true);
    dep["target"] = serde_json::json!("cfg(any())");
    let graph = fixture_pair("neo-vm", "neo-node", dep);
    assert_eq!(graph.edges.len(), 1);
    let error = graph.validate_edges(ALLOWED_EDGES).unwrap_err();
    for detail in ["hidden_node", "kind build", "optional true", "cfg(any())"] {
        assert!(error.contains(detail));
    }
}

#[test]
fn test_metadata_nested_members_and_signer_server_are_classified() {
    let mut tool = fixture_package("validation-diff", "tools/validation-diff");
    tool["publish"] = Value::Null;
    tool["dependencies"] = serde_json::json!([fixture_dependency("neo-primitives", "primitives")]);
    let graph = WorkspaceGraph::from_metadata(&fixture_metadata(vec![
        tool,
        fixture_package("state-root-diff", "tools/state-root-diff"),
        fixture_package("neo-primitives", "primitives"),
        fixture_package("neo-signer-server", "apps/signer"),
    ]))
    .unwrap();
    assert_eq!(graph.members.len(), 4);
    assert_eq!(
        graph.members["opaque-package-id:validation-diff"].kind,
        MemberKind::Tool
    );
    assert_eq!(
        graph.members["opaque-package-id:neo-signer-server"].kind,
        MemberKind::Production(Layer::Assembly)
    );
    assert_eq!(graph.dependencies("validation-diff"), ["neo-primitives"]);
    graph.validate_edges(ALLOWED_EDGES).unwrap();
}

#[test]
fn test_metadata_tests_bench_and_fuzz_have_explicit_nonproduction_roles() {
    let mut fuzz = fixture_package("neo-rs-fuzz", "fuzz");
    fuzz["metadata"] = serde_json::json!({"cargo-fuzz": true});
    let mut bench = fixture_package("neo-benches", "benches-package");
    bench["publish"] = Value::Null;
    let graph = WorkspaceGraph::from_metadata(&fixture_metadata(vec![
        fixture_package("neo-tests", "tests"),
        bench,
        fuzz,
    ]))
    .unwrap();
    for (name, kind) in [
        ("neo-tests", MemberKind::Tests),
        ("neo-benches", MemberKind::Bench),
        ("neo-rs-fuzz", MemberKind::Fuzz),
    ] {
        assert_eq!(
            graph.members[&format!("opaque-package-id:{name}")].kind,
            kind
        );
    }
}
