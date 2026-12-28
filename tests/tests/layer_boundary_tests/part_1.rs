use super::*;

#[test]
fn test_policy_matches_workspace_declarations() {
    let graph = workspace_graph();
    // One pair can have both normal and dev declarations, e.g. the node's
    // keystore dependency. Only pairs without any normal/build use are dev-only.
    let mut declared = BTreeSet::new();
    let mut compiled = BTreeSet::new();
    for edge in &graph.edges {
        let from = &graph.members[&edge.from];
        if from.kind.is_production() {
            let pair = (from.name.as_str(), graph.members[&edge.to].name.as_str());
            declared.insert(pair);
            if edge.kind != "dev" {
                compiled.insert(pair);
            }
        }
    }
    for &pair in ALLOWED_EDGES {
        assert!(declared.contains(&pair), "Stale policy edge {pair:?}");
        assert_eq!(
            DEV_ONLY_EDGES.contains(&pair),
            !compiled.contains(&pair),
            "Wrong dev-only classification for {pair:?}"
        );
    }
}

#[test]
fn test_storage_only_depends_on_primitives() {
    let dependencies: BTreeSet<_> = workspace_graph()
        .dependencies("neo-storage")
        .into_iter()
        .collect();
    assert_eq!(
        dependencies,
        BTreeSet::from(["neo-primitives"]),
        "neo-storage must keep exactly the reviewed primitive edge"
    );
}

#[test]
fn test_storage_to_primitives_is_an_exact_one_way_edge() {
    let graph = fixture_pair(
        "neo-storage",
        "neo-primitives",
        fixture_dependency("neo-primitives", "neo-primitives"),
    );
    graph.validate_edges(ALLOWED_EDGES).unwrap();
    for (from, to) in [
        ("neo-primitives", "neo-storage"),
        ("neo-storage", "neo-cryptography"),
        ("neo-storage", "neo-vm"),
    ] {
        let graph = fixture_pair(from, to, fixture_dependency(to, to));
        assert!(graph.validate_edges(ALLOWED_EDGES).is_err());
    }
}

#[test]
fn test_rocksdb_is_removed_and_mdbx_is_opt_in_at_the_storage_owner() {
    assert_eq!(
        manifest_assignment("neo-storage/Cargo.toml", "[features]", "default"),
        "[]"
    );
    assert_eq!(
        manifest_assignment("neo-storage/Cargo.toml", "[features]", "static-file"),
        "[\"dep:memmap2\"]"
    );
    assert_eq!(
        manifest_assignment("neo-storage/Cargo.toml", "[features]", "mdbx"),
        "[\"dep:libmdbx\", \"dep:mdbx-sys\", \"static-file\"]"
    );
    assert_eq!(
        manifest_assignment("tests/Cargo.toml", "[features]", "default"),
        "[]"
    );
    assert_eq!(
        manifest_assignment("neo-node/Cargo.toml", "[features]", "full"),
        "[\"mdbx\", \"admin\", \"mcp\", \"neofs-sync\", \"sqlite-wallet\"]"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let relative = "neo-storage/src/persistence/providers/mod.rs";
    let source = std::fs::read_to_string(root.join(relative)).unwrap();
    assert!(
        !source.contains("rocksdb") && !source.contains("RocksDBStoreProvider"),
        "{relative}: RocksDB must stay permanently removed"
    );
    let workspace_toml = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(
        !workspace_toml.contains("rocksdb ="),
        "Cargo.toml: rocksdb dependency must stay removed"
    );
}

// The node chooses its default feature profile. Library users select transports
// and optional extensions independently.
#[test]
fn test_optional_transports_and_extensions_are_feature_gated() {
    // Ship both operator interfaces in the standard executable. The runtime
    // tests independently require --web and --agent. Library users opt in.
    assert_eq!(
        manifest_assignment("neo-node/Cargo.toml", "[features]", "default"),
        "[\"mdbx\", \"admin\", \"mcp\"]"
    );
    assert_eq!(
        manifest_assignment("neo-node/Cargo.toml", "[features]", "mcp"),
        "[\"neo-rpc-server/mcp\"]"
    );
    assert_eq!(
        manifest_assignment("neo-rpc-server/Cargo.toml", "[features]", "mcp"),
        "[]"
    );
    // Local Netmap reads use the storage client without enabling N3 archive
    // import. Unix signal forwarding is only used by managed storage nodes.
    assert_eq!(
        manifest_assignment("neo-node/Cargo.toml", "[features]", "admin"),
        "[\"neo-rpc-server/admin\", \"dep:nix\", \"dep:neo-neofs\", \"neo-neofs/neofs-grpc\"]"
    );
    assert_eq!(
        manifest_assignment("neo-rpc-server/Cargo.toml", "[features]", "default"),
        "[]"
    );
    assert_eq!(
        manifest_assignment("neo-wallets/Cargo.toml", "[features]", "default"),
        "[\"bip39-all-languages\"]"
    );
    assert_eq!(
        manifest_assignment("neo-keystore/Cargo.toml", "[features]", "remote"),
        "[\"dep:reqwest\"]"
    );
    assert_eq!(
        manifest_assignment("neo-keystore/Cargo.toml", "[dependencies]", "reqwest"),
        "{ workspace = true, features = [\"rustls-tls\"], optional = true }"
    );
    assert_eq!(
        manifest_assignment("neo-keystore/Cargo.toml", "[features]", "default"),
        "[]"
    );
    assert_eq!(
        manifest_assignment("neo-keystore/Cargo.toml", "[features]", "hsm"),
        "[\"dep:futures\", \"dep:rpassword\"]"
    );
    assert_eq!(
        manifest_assignment("neo-keystore/Cargo.toml", "[features]", "tee"),
        "[\"dep:base64\", \"dep:sha2\", \"dep:hkdf\", \"dep:aes-gcm\", \"dep:ring\", \"neo-cryptography/pqc\"]"
    );
    for dependency in [
        "rpassword",
        "hidapi",
        "cryptoki",
        "hkdf",
        "aes-gcm",
        "libloading",
        "sgx-isa",
        "tonic",
        "prost",
    ] {
        assert!(
            manifest_assignment("neo-keystore/Cargo.toml", "[dependencies]", dependency)
                .contains("optional = true"),
            "neo-keystore must keep {dependency} optional"
        );
    }
    assert_eq!(
        manifest_assignment("neo-execution/Cargo.toml", "[features]", "default"),
        "[\"ledger\"]"
    );
    assert_eq!(
        manifest_assignment("neo-node/Cargo.toml", "[features]", "ai-diagnostics"),
        "[\"dep:neo-probe\", \"neo-system/quarantine\"]"
    );
    assert!(
        manifest_assignment("neo-node/Cargo.toml", "[dependencies]", "neo-probe")
            .contains("optional = true"),
        "neo-node must keep neo-probe optional behind ai-diagnostics"
    );
    // The retired backend must also stay out of the assembly crate.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let node = std::fs::read_to_string(root.join("neo-node/Cargo.toml")).unwrap();
    let mut section = "";
    for line in node.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            section = trimmed;
            continue;
        }
        if section.contains("dependencies") {
            assert!(
                !trimmed.starts_with("rocksdb =") && !trimmed.starts_with("rocksdb."),
                "neo-node/Cargo.toml ({section}): RocksDB has been removed"
            );
        }
    }
}

#[test]
fn test_neo_primitives_has_no_neo_dependencies() {
    assert!(
        workspace_graph().dependencies("neo-primitives").is_empty(),
        "neo-primitives must have no neo-* dependencies"
    );
}

#[test]
fn test_crypto_only_depends_on_layer_0() {
    for dep in workspace_graph().dependencies("neo-cryptography") {
        assert_eq!(
            dep, "neo-primitives",
            "neo-cryptography has an unauthorized dependency: {dep}"
        );
    }
}

#[test]
fn test_strict_production_invariants() {
    let graph = workspace_graph();
    assert_eq!(
        graph.production_dependencies("neo-protocol"),
        BTreeSet::from(["neo-primitives", "neo-cryptography"]),
        "neo-protocol production deps must stay strictly L0"
    );
    assert_eq!(
        graph.production_dependencies("neo-p2p"),
        BTreeSet::from(["neo-primitives", "neo-cryptography", "neo-protocol"]),
        "neo-p2p production deps must not pull in neo-vm/neo-execution/neo-storage/neo-wallets"
    );
    assert_eq!(
        graph.production_dependencies("neo-consensus"),
        BTreeSet::from(["neo-primitives", "neo-cryptography", "neo-protocol"]),
        "neo-consensus production deps must not pull in neo-vm/neo-wallets/neo-execution/neo-storage"
    );
    assert_eq!(
        graph
            .dependencies("neo-wallets")
            .into_iter()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["neo-primitives", "neo-cryptography", "neo-protocol"]),
        "neo-wallets must stay completely free of neo-execution/neo-storage/neo-vm (even dev/optional)"
    );
    assert!(
        !graph.dependencies("neo-system").contains(&"neo-oracle"),
        "neo-system must not depend on neo-oracle (inverted plugin edge)"
    );
    assert!(
        !graph.dependencies("neo-rpc-server").contains(&"neo-oracle"),
        "neo-rpc-server must not depend directly on neo-oracle"
    );
    assert_eq!(
        graph.production_dependencies("neo-light-client"),
        BTreeSet::from([
            "neo-primitives",
            "neo-cryptography",
            "neo-mpt",
            "neo-protocol",
            "neo-wallets"
        ]),
        "neo-light-client production deps must stay free of neo-execution/neo-storage/neo-vm"
    );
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
    let mut dep = fixture_dependency("neo-primitives", "nested/renamed-primitives-directory");
    dep["rename"] = serde_json::json!("neo_prim");
    let mut vm = fixture_package("neo-vm", "execution/runtime");
    vm["dependencies"] = serde_json::json!([dep]);
    let graph = WorkspaceGraph::from_metadata(&fixture_metadata(vec![
        vm,
        fixture_package("neo-primitives", "nested/renamed-primitives-directory"),
    ]))
    .unwrap();
    assert_eq!(graph.dependencies("neo-vm"), ["neo-primitives"]);
    assert_eq!(graph.edges[0].alias, "neo_prim");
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
fn test_metadata_nested_tool_and_assembly_are_classified() {
    let mut tool = fixture_package("state-root-diff", "tools/state-root-diff");
    tool["publish"] = Value::Null;
    tool["dependencies"] = serde_json::json!([fixture_dependency("neo-primitives", "primitives")]);
    let graph = WorkspaceGraph::from_metadata(&fixture_metadata(vec![
        tool,
        fixture_package("neo-parity-oracle", "tools/parity-oracle"),
        fixture_package("neo-primitives", "primitives"),
        fixture_package("neo-node", "apps/node"),
    ]))
    .unwrap();
    assert_eq!(graph.members.len(), 4);
    assert_eq!(
        graph.members["opaque-package-id:state-root-diff"].kind,
        MemberKind::Tool
    );
    assert_eq!(
        graph.members["opaque-package-id:neo-node"].kind,
        MemberKind::Production(Layer::Assembly)
    );
    assert_eq!(graph.dependencies("state-root-diff"), ["neo-primitives"]);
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

#[test]
fn test_neo_probe_has_zero_wallet_or_keystore_dependency() {
    let graph = workspace_graph();
    let mut visited = BTreeSet::new();
    let mut queue = vec!["neo-probe".to_string()];
    while let Some(current) = queue.pop() {
        if !visited.insert(current.clone()) {
            continue;
        }
        for dep in graph.dependencies(&current) {
            queue.push(dep.to_string());
        }
    }
    assert!(
        !visited.contains("neo-wallets"),
        "neo-probe must never transitively depend on neo-wallets (key isolation invariant)"
    );
    assert!(
        !visited.contains("neo-keystore"),
        "neo-probe must never transitively depend on neo-keystore (key isolation invariant)"
    );
}
