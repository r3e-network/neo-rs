//! Enterprise container packaging, backup script, and supply-chain hygiene checks.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn read_root_file(rel: &str) -> String {
    let path = workspace_root().join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
}

fn parse_toml_string_array(text: &str, key: &str) -> BTreeSet<String> {
    let mut in_array = false;
    let mut out = BTreeSet::new();
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if !in_array {
            if let Some(rest) = line.strip_prefix(key) {
                let rest = rest.trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    let after_eq = after_eq.trim_start();
                    if let Some(after_bracket) = after_eq.strip_prefix('[') {
                        in_array = true;
                        for seg in after_bracket.split(',') {
                            let s = seg.trim().trim_end_matches(']').trim();
                            if let Some(unq) = s.strip_prefix('"').and_then(|v| v.strip_suffix('"'))
                            {
                                out.insert(unq.to_string());
                            }
                        }
                        if after_bracket.contains(']') {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        for seg in line.split(',') {
            let s = seg.trim().trim_end_matches(']').trim();
            if let Some(unq) = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
                out.insert(unq.to_string());
            }
        }
        if line.contains(']') {
            break;
        }
    }
    out
}

fn copied_dirs(dockerfile: &str) -> BTreeSet<String> {
    let mut dirs = BTreeSet::new();
    for line in dockerfile.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("COPY ") else {
            continue;
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() == 2 && parts[0].ends_with('/') {
            dirs.insert(parts[0].trim_end_matches('/').to_string());
        }
    }
    dirs
}

#[test]
fn dockerfiles_copy_every_workspace_member_and_default_to_mdbx() {
    let root_toml = read_root_file("Cargo.toml");
    let mut expected: BTreeSet<String> = parse_toml_string_array(&root_toml, "members")
        .into_iter()
        .map(|member| member.split('/').next().unwrap_or(&member).to_string())
        .collect();
    assert!(!expected.is_empty(), "must parse [workspace].members");
    expected.insert("scripts".to_string());

    for rel in ["Dockerfile", "deployment/mainnet/Dockerfile"] {
        let content = read_root_file(rel);
        let copied = copied_dirs(&content);
        assert_eq!(
            copied, expected,
            "{rel} COPY directories must match [workspace].members + scripts"
        );
        assert!(
            !content.contains("NEO_BACKEND=rocksdb"),
            "{rel} must not default NEO_BACKEND to removed rocksdb engine"
        );
    }
}

#[test]
fn cargo_toml_and_deny_toml_enforce_enterprise_hygiene() {
    let root_toml = read_root_file("Cargo.toml");
    let excludes = parse_toml_string_array(&root_toml, "exclude");
    assert!(
        excludes.contains("zkvm"),
        "[workspace].exclude must include standalone zkvm workspace"
    );

    let deny_toml = read_root_file("deny.toml");
    assert!(
        deny_toml
            .lines()
            .any(|l| l.split('#').next().unwrap_or("").trim() == "all-features = true"),
        "deny.toml [graph].all-features must be true"
    );
    assert!(
        deny_toml
            .lines()
            .any(|l| l.split('#').next().unwrap_or("").trim() == "yanked = \"deny\""),
        "deny.toml [advisories].yanked must be \"deny\""
    );
}

#[test]
fn restore_backup_script_targets_mdbx_and_verifies_checksums() {
    let script = read_root_file("scripts/restore-backup.sh");
    assert!(
        script.contains("mdbx.dat"),
        "restore script must verify mdbx.dat"
    );
    assert!(
        script.contains("mdbx.lck"),
        "restore script must check mdbx.lck"
    );
    assert!(
        !script.contains("$copy/CURRENT"),
        "restore script must not check removed RocksDB CURRENT marker"
    );
    assert!(
        script.contains("consensus-watermark-"),
        "restore script must preserve higher local double-sign watermarks"
    );
}
