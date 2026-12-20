#![allow(dead_code, unused_imports)]
//! Four-layer architecture guard using Cargo's complete dependency declarations.
//! L0: foundations; L1: protocol/execution; L2: services; L3: assembly.
//! Numeric layer order never grants an edge. Every production edge is reviewed.

use neo_cryptography::Hex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Foundation,
    ProtocolExecution,
    Services,
    Assembly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberKind {
    Production(Layer),
    Tests,
    Tool,
    Bench,
    Fuzz,
}

impl MemberKind {
    fn is_production(self) -> bool {
        matches!(self, Self::Production(_))
    }
}

fn classify(name: &str, relative_manifest: &Path, package: &Value) -> Result<MemberKind, String> {
    use Layer::*;
    let production = match name {
        "neo-primitives" | "neo-cryptography" | "neo-mpt" | "neo-config"
        | "neo-storage" => Some(Foundation),
        "neo-vm"
        | "neo-protocol"
        | "neo-execution" => Some(ProtocolExecution),
        "neo-p2p" | "neo-consensus" | "neo-rpc-server"
        | "neo-telemetry" | "neo-neofs" | "neo-oracle"
        | "neo-wallets" | "neo-keystore" | "neo-probe" | "neo-system"
        // Browser light client and its WebAssembly shell: header chain, state
        // proofs and transaction signing over the execution vocabulary and the
        // core wallet; no node, storage backend or sockets.
        | "neo-light-client" | "neo-web" => Some(Services),
        "neo-node" => Some(Assembly),
        _ => None,
    };
    if let Some(layer) = production {
        return Ok(MemberKind::Production(layer));
    }
    // Nonproduction exceptions are exact identities AND workspace-relative paths.
    // No directory-prefix, publish=false, or unknown-name fallback is sufficient.
    let kind = match (name, relative_manifest.to_str()) {
        ("neo-tests", Some("tests/Cargo.toml")) => MemberKind::Tests,
        ("neo-benches", Some("benches-package/Cargo.toml")) => MemberKind::Bench,
        ("state-root-diff", Some("tools/state-root-diff/Cargo.toml"))
        | ("neo-anvil", Some("tools/neo-anvil/Cargo.toml"))
        | ("neo-validator", Some("tools/neo-validator/Cargo.toml"))
        | ("neo-parity-oracle", Some("tools/parity-oracle/Cargo.toml"))
        | ("neo-parity-fuzz", Some("tools/parity-fuzz/Cargo.toml")) => MemberKind::Tool,
        ("neo-rs-fuzz", Some("fuzz/Cargo.toml")) if package["metadata"]["cargo-fuzz"] == true => {
            MemberKind::Fuzz
        }
        _ => {
            return Err(format!(
                "Unclassified workspace member {name} at {}",
                relative_manifest.display()
            ));
        }
    };
    // Existing tools/bench have no publish restriction in their manifests;
    // their exemption is the exact reviewed name/path, not a publish heuristic.
    if matches!(kind, MemberKind::Tests | MemberKind::Fuzz)
        && package["publish"] != serde_json::json!([])
    {
        return Err(format!("Nonproduction member {name} must be publish=false"));
    }
    Ok(kind)
}

// Reviewed production edges, including explicit same-layer edges. Planned names
// above reserve ownership only; no new crates/manifests are created by this test.
const ALLOWED_EDGES: &[(&str, &str)] = &[
    ("neo-storage", "neo-primitives"),
    ("neo-cryptography", "neo-primitives"),
    ("neo-mpt", "neo-cryptography"),
    ("neo-mpt", "neo-primitives"),
    ("neo-vm", "neo-cryptography"),
    ("neo-vm", "neo-primitives"),
    ("neo-protocol", "neo-config"),
    ("neo-protocol", "neo-cryptography"),
    ("neo-protocol", "neo-primitives"),
    ("neo-p2p", "neo-cryptography"),
    ("neo-p2p", "neo-primitives"),
    ("neo-p2p", "neo-protocol"),
    // Test-only edge (kind dev): remote_node/bloom_filter unit tests use OpCode.
    ("neo-p2p", "neo-vm"),
    ("neo-neofs", "neo-cryptography"),
    ("neo-oracle", "neo-cryptography"),
    ("neo-oracle", "neo-execution"),
    ("neo-oracle", "neo-neofs"),
    ("neo-oracle", "neo-p2p"),
    ("neo-oracle", "neo-primitives"),
    ("neo-oracle", "neo-protocol"),
    ("neo-oracle", "neo-vm"),
    ("neo-oracle", "neo-wallets"),
    ("neo-consensus", "neo-cryptography"),
    ("neo-consensus", "neo-primitives"),
    ("neo-consensus", "neo-protocol"),
    // Test-only edge (kind dev): recovery tests use ScriptBuilder.
    ("neo-consensus", "neo-vm"),
    // Test-only edge (kind dev): mempool/consensus tests use wallet fixtures.
    ("neo-consensus", "neo-wallets"),
    // Phase 2 S5: neo-rpc-client merged into neo-rpc-server::client;
    // neo-rpc-server keeps the shared client + server surface.
    ("neo-rpc-server", "neo-primitives"),
    ("neo-rpc-server", "neo-cryptography"),
    ("neo-rpc-server", "neo-mpt"),
    ("neo-rpc-server", "neo-protocol"),
    ("neo-rpc-server", "neo-storage"),
    ("neo-rpc-server", "neo-vm"),
    ("neo-rpc-server", "neo-execution"),
    // Same-layer service edges exercised by RPC request handlers.
    ("neo-rpc-server", "neo-wallets"),
    ("neo-rpc-server", "neo-system"),
    // Phase 1 S1: RPC server relay/session bind the extracted P2P surface.
    ("neo-rpc-server", "neo-p2p"),
    ("neo-rpc-server", "neo-oracle"),
    // Phase 1 S3: RPC server state endpoints bind the extracted state service.
    // neo-tee, neo-hsm, and neo-signer-server merged into neo-wallets.
    // neo-probe merged into neo-node; neo-validator extracted to tools/neo-validator.
    // Optional `admin` feature: dependency-free web console mounted by the
    // daemon; the console itself has no internal dependencies.
    ("neo-node", "neo-consensus"),
    ("neo-node", "neo-cryptography"),
    ("neo-node", "neo-mpt"),
    // Optional `neofs-sync` feature lives in neo-system::oracle.
    ("neo-node", "neo-p2p"),
    ("neo-node", "neo-neofs"),
    ("neo-node", "neo-oracle"),
    ("neo-node", "neo-rpc-server"),
    ("neo-node", "neo-telemetry"),
    ("neo-node", "neo-vm"),
    // Assembly composes lower layers directly; reviewed downward edges.
    ("neo-node", "neo-primitives"),
    ("neo-node", "neo-protocol"),
    ("neo-node", "neo-wallets"),
    ("neo-node", "neo-keystore"),
    ("neo-node", "neo-probe"),
    ("neo-node", "neo-storage"),
    ("neo-node", "neo-system"),
    // Wave B/C consumer repoints: direct deps on authoritative crates.
    ("neo-node", "neo-execution"),
    ("neo-node", "neo-config"),
    // Native implementations may use the engine, never the reverse direction.
    // Decomposed protocol/execution crates (Phase 2), verified one by one
    // against locked `cargo metadata` declarations; downward edges only.
    ("neo-execution", "neo-cryptography"),
    ("neo-execution", "neo-mpt"),
    ("neo-execution", "neo-primitives"),
    ("neo-execution", "neo-protocol"),
    ("neo-execution", "neo-storage"),
    ("neo-execution", "neo-vm"),
    ("neo-execution", "neo-config"),
    ("neo-wallets", "neo-cryptography"),
    ("neo-wallets", "neo-primitives"),
    ("neo-wallets", "neo-protocol"),
    // Wallet helpers construct and sign transactions/contracts; downward edges.
    ("neo-wallets", "neo-execution"),
    ("neo-wallets", "neo-storage"),
    ("neo-wallets", "neo-vm"),
    ("neo-keystore", "neo-cryptography"),
    ("neo-keystore", "neo-primitives"),
    ("neo-keystore", "neo-protocol"),
    ("neo-keystore", "neo-wallets"),
    ("neo-probe", "neo-cryptography"),
    ("neo-probe", "neo-execution"),
    ("neo-probe", "neo-primitives"),
    ("neo-probe", "neo-protocol"),
    ("neo-probe", "neo-storage"),
    ("neo-probe", "neo-vm"),
    ("neo-system", "neo-cryptography"),
    ("neo-system", "neo-mpt"),
    ("neo-system", "neo-execution"),
    ("neo-system", "neo-storage"),
    // Task W3-C2: the moved converters (and NeoSystem unit tests) build
    // execution payload types directly.
    ("neo-system", "neo-protocol"),
    // Task W3-C2: the P2P actors moved in and bind to the shared caches
    // (HashSetCache/RelayCache) exposed by the neutral codec crate.
    // Task W3-C2: `oracle_service` composes neo_oracle.
    ("neo-system", "neo-p2p"),
    ("neo-system", "neo-oracle"),
    // Phase 1 S3: the state-service shim (`pub use neo_state_service as
    // state_service`) binds the extracted service; same-layer service edge,
    // same pattern as neo-p2p/neo-mempool.
    ("neo-system", "neo-primitives"),
    // Task 208: state verification service moved from neo-core into
    // neo-system; it binds directly to the unified signing service (now in
    // neo-wallets) and builds witness invocation scripts with VM opcodes.
    ("neo-system", "neo-wallets"),
    ("neo-system", "neo-vm"),
    // Task 230 (D2 phase 1): authoritative CoreError/CoreResult live in
    // neo-smart-contract; neo-system binds them directly instead of the
    // neo-core error re-export shim.
    // Browser light client: header chain, state proofs and transaction signing
    // over the execution vocabulary and the core wallet (same-layer edge, same
    // pattern as neo-rpc-client -> neo-wallets).
    ("neo-light-client", "neo-cryptography"),
    ("neo-light-client", "neo-mpt"),
    ("neo-light-client", "neo-execution"),
    ("neo-light-client", "neo-primitives"),
    ("neo-light-client", "neo-protocol"),
    ("neo-light-client", "neo-vm"),
    ("neo-light-client", "neo-wallets"),
    // WebAssembly shell over the light client (same-layer edge).
    ("neo-web", "neo-cryptography"),
    ("neo-web", "neo-light-client"),
    ("neo-web", "neo-primitives"),
    ("neo-web", "neo-protocol"),
    // Test-only edge (kind dev): the transfer witness is checked with the
    // verifier of the node.
    ("neo-web", "neo-execution"),
    ("neo-web", "neo-wallets"),
];

// Policy edges that exist ONLY as Cargo dev-dependencies (test-only). Cargo
// permits a dev-dependency cycle, so the acyclic guard ignores dev edges. The
// static-policy fixture must mark these kind=dev as well; otherwise it flattens
// them into normal edges and fabricates a cycle that cannot occur in the real
// metadata graph (e.g. neo-mempool <-> neo-wallets).
const DEV_ONLY_EDGES: &[(&str, &str)] = &[
    ("neo-consensus", "neo-wallets"),
    ("neo-consensus", "neo-vm"),
    ("neo-light-client", "neo-execution"),
    ("neo-light-client", "neo-vm"),
    ("neo-web", "neo-execution"),
    // Phase 1 S1: OpCode is used only by remote_node/bloom_filter unit tests.
    // Scheduling tests use a local in-memory P2PContext stub, so no dev edge
    // back to neo-system exists (a dev cycle would duplicate the trait).
    ("neo-p2p", "neo-vm"),
];

#[derive(Debug)]
struct Member {
    name: String,
    kind: MemberKind,
}

#[derive(Debug)]
struct Edge {
    from: String,
    to: String,
    alias: String,
    kind: String,
    optional: bool,
    target: Option<String>,
}

#[derive(Debug)]
struct WorkspaceGraph {
    members: BTreeMap<String, Member>,
    edges: Vec<Edge>,
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("Metadata field {key} must be a string"))
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    value[key]
        .as_array()
        .ok_or_else(|| format!("Metadata field {key} must be an array"))
}

fn nullable_text(value: &Value, key: &str) -> Result<Option<String>, String> {
    match value.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(format!(
            "Metadata field {key} must be present and null or a string"
        )),
    }
}

fn normalized_path(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!(
            "Metadata path must be absolute: {}",
            path.display()
        ));
    }
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    return Err("Metadata path escapes its root".into());
                }
            }
            _ => result.push(component.as_os_str()),
        }
    }
    Ok(result)
}

impl WorkspaceGraph {
    fn from_metadata(metadata: &Value) -> Result<Self, String> {
        if metadata["version"] != 1 {
            return Err("Expected Cargo metadata format version 1".into());
        }
        let root = normalized_path(Path::new(text(metadata, "workspace_root")?))?;
        let mut packages = BTreeMap::new();
        for package in array(metadata, "packages")? {
            let id = text(package, "id")?;
            if packages.insert(id, package).is_some() {
                return Err(format!("Duplicate package identity {id}"));
            }
        }
        let mut members = BTreeMap::new();
        let mut paths = BTreeMap::new();
        let mut names = BTreeMap::new();
        for id in array(metadata, "workspace_members")? {
            let id = id
                .as_str()
                .ok_or("Workspace member identity must be a string")?;
            let package = packages
                .get(id)
                .ok_or_else(|| format!("Missing workspace package identity {id}"))?;
            let name = text(package, "name")?;
            let manifest = normalized_path(Path::new(text(package, "manifest_path")?))?;
            if manifest.file_name().and_then(|n| n.to_str()) != Some("Cargo.toml") {
                return Err(format!("Invalid manifest for {id}: {}", manifest.display()));
            }
            let relative = manifest
                .strip_prefix(&root)
                .map_err(|_| format!("Member {id} is outside workspace root"))?;
            // Normalize separators for exact nonproduction paths on Windows.
            let relative = PathBuf::from(relative.to_string_lossy().replace('\\', "/"));
            let kind = classify(name, &relative, package)?;
            if paths
                .insert(manifest.parent().unwrap().to_path_buf(), id.to_owned())
                .is_some()
                || names.insert(name.to_owned(), id.to_owned()).is_some()
                || members
                    .insert(
                        id.to_owned(),
                        Member {
                            name: name.to_owned(),
                            kind,
                        },
                    )
                    .is_some()
            {
                return Err(format!("Duplicate workspace name/path/identity: {id}"));
            }
        }
        if members.is_empty() {
            return Err("Workspace has no classified members".into());
        }
        let mut edges = Vec::new();
        for id in members.keys() {
            for dep in array(packages[id.as_str()], "dependencies")? {
                let name = text(dep, "name")?;
                let alias = nullable_text(dep, "rename")?.unwrap_or_else(|| name.to_owned());
                let kind = nullable_text(dep, "kind")?.unwrap_or_else(|| "normal".into());
                if !["normal", "build", "dev"].contains(&kind.as_str()) {
                    return Err(format!("Unsupported dependency kind {kind}"));
                }
                let optional = dep["optional"]
                    .as_bool()
                    .ok_or("Dependency optional must be a bool")?;
                let target = nullable_text(dep, "target")?;
                let source = nullable_text(dep, "source")?;
                // Cargo omits `path` altogether for registry/git declarations.
                let path = if dep.get("path").is_some() {
                    nullable_text(dep, "path")?
                } else {
                    None
                };
                let by_name = names.get(name);
                let by_path = path
                    .as_deref()
                    .map(|p| normalized_path(Path::new(p)))
                    .transpose()?
                    .and_then(|p| paths.get(&p));
                let to = match (by_name, by_path) {
                    (Some(named), Some(located)) if named == located && source.is_none() => located,
                    (None, None)
                        if path.is_none() && source.is_some() && !name.starts_with("neo-") =>
                    {
                        continue;
                    }
                    _ => {
                        return Err(format!(
                            "Internal dependency identity/path mismatch: {} -> {name} (alias {alias}, path {path:?})",
                            members[id].name
                        ));
                    }
                };
                // Declarations, not resolve.nodes, preserve every optional/target
                // edge even when default features or the host do not enable it.
                edges.push(Edge {
                    from: id.clone(),
                    to: to.clone(),
                    alias,
                    kind,
                    optional,
                    target,
                });
            }
        }
        Ok(Self { members, edges })
    }

    fn dependencies(&self, name: &str) -> Vec<&str> {
        let id = self
            .members
            .iter()
            .find(|(_, member)| member.name == name)
            .map_or_else(
                || panic!("Required workspace member missing: {name}"),
                |(id, _)| id,
            );
        self.edges
            .iter()
            .filter(|edge| &edge.from == id)
            .map(|edge| self.members[&edge.to].name.as_str())
            .collect()
    }

    fn production_dependencies(&self, name: &str) -> BTreeSet<&str> {
        let id = self
            .members
            .iter()
            .find(|(_, member)| member.name == name)
            .map_or_else(
                || panic!("Required workspace member missing: {name}"),
                |(id, _)| id,
            );
        self.edges
            .iter()
            .filter(|edge| &edge.from == id && edge.kind != "dev")
            .map(|edge| self.members[&edge.to].name.as_str())
            .collect()
    }

    fn validate_edges(&self, allowed: &[(&str, &str)]) -> Result<(), String> {
        for edge in &self.edges {
            let from = &self.members[&edge.from];
            let to = &self.members[&edge.to];
            let pair = (from.name.as_str(), to.name.as_str());
            if from.kind.is_production() && (!to.kind.is_production() || !allowed.contains(&pair)) {
                return Err(format!(
                    "Forbidden dependency {} -> {} (alias {}, kind {}, optional {}, target {:?})",
                    from.name, to.name, edge.alias, edge.kind, edge.optional, edge.target
                ));
            }
            if from.kind.is_production() && edge.kind != "dev" && DEV_ONLY_EDGES.contains(&pair) {
                return Err(format!(
                    "Dev-only edge promoted to production: {} -> {} (kind {})",
                    from.name, to.name, edge.kind
                ));
            }
        }
        self.validate_acyclic()
    }

    fn validate_acyclic(&self) -> Result<(), String> {
        fn visit<'a>(
            graph: &'a WorkspaceGraph,
            id: &'a str,
            done: &mut BTreeSet<&'a str>,
            active: &mut Vec<&'a str>,
        ) -> Result<(), String> {
            if let Some(start) = active.iter().position(|node| *node == id) {
                let mut cycle: Vec<_> = active[start..]
                    .iter()
                    .map(|node| graph.members[*node].name.as_str())
                    .collect();
                cycle.push(graph.members[id].name.as_str());
                return Err(format!("Circular dependency: {}", cycle.join(" -> ")));
            }
            if done.contains(id) {
                return Ok(());
            }
            active.push(id);
            // Cargo permits dev-dependency cycles (a crate's tests may depend on
            // a crate that depends back on it). Only normal and build edges form
            // a real compile-time cycle, so dev edges are excluded here.
            for edge in graph
                .edges
                .iter()
                .filter(|edge| edge.from == id && edge.kind != "dev")
            {
                visit(graph, &edge.to, done, active)?;
            }
            active.pop();
            done.insert(id);
            Ok(())
        }
        let mut done = BTreeSet::new();
        for id in self.members.keys() {
            visit(self, id, &mut done, &mut Vec::new())?;
        }
        Ok(())
    }
}

fn workspace_graph() -> &'static WorkspaceGraph {
    static GRAPH: OnceLock<WorkspaceGraph> = OnceLock::new();
    GRAPH.get_or_init(|| {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Cargo.toml");
        // Use the Cargo executable that compiled this target; never a network or
        // unlocked fallback. --no-deps needs no resolved third-party packages.
        let output = Command::new(env!("CARGO"))
            .args([
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--locked",
                "--offline",
                "--manifest-path",
            ])
            .arg(manifest)
            .output()
            .expect("Failed to execute locked/offline Cargo metadata");
        assert!(
            output.status.success(),
            "Cargo metadata failed (no network/unlocked retry): {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let metadata: Value =
            serde_json::from_slice(&output.stdout).expect("Invalid Cargo metadata JSON");
        WorkspaceGraph::from_metadata(&metadata)
            .unwrap_or_else(|error| panic!("Architecture metadata rejected: {error}"))
    })
}

fn manifest_assignment(relative: &str, section: &str, key: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let source = std::fs::read_to_string(root.join(relative)).unwrap();
    let mut active = false;
    let mut values = Vec::new();
    for line in source.lines() {
        let line = line.split('#').next().unwrap().trim();
        if line.starts_with('[') {
            active = line == section;
        } else if active
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == key
        {
            values.push(value.trim().to_owned());
        }
    }
    assert_eq!(values.len(), 1, "{relative}: expected one {section} {key}");
    values.pop().unwrap()
}

// Fixtures contain Cargo metadata declarations only: no temporary manifests,
// project creation, downloads, feature activation, or compilation subprocesses.
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("metadata-fixture-not-created")
}

fn fixture_package(name: &str, relative: &str) -> Value {
    serde_json::json!({
        "id": format!("opaque-package-id:{name}"), "name": name,
        "manifest_path": fixture_root().join(relative).join("Cargo.toml"),
        "publish": [], "metadata": {}, "dependencies": []
    })
}

fn fixture_dependency(name: &str, relative: &str) -> Value {
    serde_json::json!({
        "name": name, "rename": null, "kind": null, "optional": false,
        "source": null, "target": null, "path": fixture_root().join(relative)
    })
}

fn fixture_metadata(packages: Vec<Value>) -> Value {
    let members: Vec<_> = packages
        .iter()
        .map(|package| package["id"].clone())
        .collect();
    serde_json::json!({
        "version": 1, "workspace_root": fixture_root(), "workspace_members": members,
        "packages": packages, "resolve": null
    })
}

fn fixture_pair(from: &str, to: &str, dependency: Value) -> WorkspaceGraph {
    let mut source = fixture_package(from, from);
    source["dependencies"] = serde_json::json!([dependency]);
    WorkspaceGraph::from_metadata(&fixture_metadata(vec![source, fixture_package(to, to)])).unwrap()
}

#[path = "layer_boundary_tests/part_1.rs"]
mod part_1;
#[path = "layer_boundary_tests/part_2.rs"]
mod part_2;
