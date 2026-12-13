#![allow(dead_code, unused_imports)]
use super::*;
use crate::test_support::{read_workspace_file, workspace_root};
use neo_protocol::ProtocolSettings;
use std::sync::Mutex;
use std::{env, fs};
use tempfile::TempDir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn set_env_var<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(key: K, value: V) {
    // SAFETY: Tests serialize access around this process-global variable and
    // restore it before releasing the lock.
    #[allow(unused_unsafe)]
    unsafe {
        env::set_var(key, value);
    }
}

fn remove_env_var<K: AsRef<std::ffi::OsStr>>(key: K) {
    // SAFETY: Tests serialize access around this process-global variable and
    // restore it before releasing the lock.
    #[allow(unused_unsafe)]
    unsafe {
        env::remove_var(key);
    }
}

// --- [storage] row cache --------------------------------------------------

const MIB: usize = 1024 * 1024;

// ---- Container images ------------------------------------------------------
//
// The images are only built by the release workflow, so nothing else notices
// when they stop tracking the workspace: the root Dockerfile listed three
// crates that no longer exist and missed thirteen that do.

/// Workspace members as written in Cargo.toml (`tools/validation-diff`, ...).
fn workspace_members() -> Vec<String> {
    let manifest = read_workspace_file("Cargo.toml");
    let mut members = Vec::new();
    let mut in_members = false;
    for line in manifest.lines() {
        let line = line.trim();
        if !in_members {
            in_members = line.starts_with("members") && line.ends_with('[');
            continue;
        }
        if line.starts_with(']') {
            break;
        }
        if let Some(member) = line
            .strip_prefix('"')
            .and_then(|rest| rest.split('"').next())
            .filter(|member| !member.is_empty())
        {
            members.push(member.replace('\\', "/"));
        }
    }
    assert!(members.len() >= 25, "parsed {} members", members.len());
    members
}

/// Directories a Dockerfile copies into the build (`COPY neo-node/ neo-node/`).
/// The last token of a `COPY` line is the destination and is skipped.
fn copied_directories(dockerfile: &str) -> std::collections::BTreeSet<String> {
    dockerfile
        .lines()
        .filter_map(|line| line.trim().strip_prefix("COPY "))
        .filter_map(|line| {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            tokens.split_last().map(|(_, sources)| sources.to_vec())
        })
        .flatten()
        .filter(|token| token.ends_with('/') && !token.starts_with("--"))
        .map(|dir| dir.trim_end_matches('/').to_string())
        .collect()
}

/// The builder stage: from the base image up to and including the compile.
fn builder_stage(dockerfile: &str) -> Vec<&str> {
    let end = dockerfile
        .lines()
        .position(|line| line.starts_with("RUN cargo build"))
        .unwrap_or_else(|| panic!("no cargo build in:\n{dockerfile}"));
    let start = dockerfile
        .lines()
        .position(|line| line.starts_with("FROM "))
        .unwrap_or_else(|| panic!("no FROM in:\n{dockerfile}"));
    dockerfile
        .lines()
        .skip(start)
        .take(end + 1 - start)
        .collect()
}

/// Every leaf of a TOML document as `table.key = value` entries.
fn flatten_toml(
    value: &toml::Value,
    prefix: &str,
    out: &mut std::collections::BTreeMap<String, String>,
) {
    match value {
        toml::Value::Table(table) => {
            for (key, child) in table {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_toml(child, &path, out);
            }
        }
        leaf => {
            out.insert(prefix.to_string(), leaf.to_string());
        }
    }
}

mod part_1;
mod part_2;
