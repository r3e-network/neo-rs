//! Verify only complete SP1 contract-state coverage. No proving, native
//! fallback, mixed execution or inference of application history occurs here.

mod process;

#[cfg(test)]
mod tests;

use super::{
    Package, Path, PathBuf, Policy, ProtocolSettings, SnapshotProof, digest, hash, present,
};
use anyhow::{Context, Result, bail, ensure};
use neo_system::snapshot_history::{SnapshotProofMode, SnapshotProofScope};
use serde::{Deserialize, Serialize};
use std::fs;
use std::time::Duration;

const MAX_PROOF: u64 = 128 * 1024 * 1024;
const MAX_SHARDS: u64 = 131_072;
const MAX_ROWS: u64 = 8192;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Requirement {
    verifier_sha256: String,
    expected_vkey: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    proof: Option<PathBuf>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    proofs: Option<PathBuf>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    rows_per_shard: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SingleVerdict {
    scope: SnapshotProofScope,
    verified: bool,
    vkey: String,
    journal: String,
    #[serde(rename = "setup_ms")]
    _setup_ms: u64,
    #[serde(rename = "verify_ms")]
    _verify_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardVerdict {
    scope: SnapshotProofScope,
    verified: bool,
    vkey: String,
    height: u32,
    state_root: String,
    root_checked: bool,
    rows: u64,
    state_sha256: String,
    shards: u64,
    verified_shards: u64,
    proven_rows: u64,
    generated_shards: u64,
    native_rows: u64,
}

fn check_file(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).context("missing local NCSP proof file")?;
    ensure!(
        meta.is_file() && (1..=MAX_PROOF).contains(&meta.len()),
        "NCSP proof must be a nonempty regular file of at most 128 MiB"
    );
    Ok(())
}

/// Check the inexpensive constraints before scanning a potentially large
/// archive. The pinned verifier derives the actual plan from the stream.
fn shard_count(path: &Path) -> Result<u64> {
    ensure!(path.is_dir(), "missing NCSP proof directory");
    let mut count = 0;
    for item in fs::read_dir(path)? {
        let item = item?;
        let path = item.path();
        if path.extension().is_some_and(|s| s == "proof") {
            count += 1;
            ensure!(count <= MAX_SHARDS, "too many NCSP shard proofs");
        }
    }
    ensure!(count != 0, "missing NCSP shard proofs");
    for i in 0..count {
        check_file(&path.join(format!("part-{i:06}.proof")))
            .with_context(|| format!("missing or invalid NCSP proof for shard {i}"))?;
    }
    Ok(count)
}

impl Requirement {
    pub(super) fn resolve(&mut self, dir: &Path) -> Result<()> {
        ensure!(
            digest(&self.verifier_sha256) && hash(&self.expected_vkey),
            "invalid NCSP policy verifier SHA-256 or program key"
        );
        let path = match (&mut self.proof, &mut self.proofs, self.rows_per_shard) {
            (Some(file), None, None) => file,
            (None, Some(directory), Some(1..=MAX_ROWS)) => directory,
            _ => bail!(
                "NCSP policy needs exactly one proof or a proof directory and rows_per_shard in 1..=8192"
            ),
        };
        ensure!(!path.as_os_str().is_empty(), "empty NCSP policy proof path");
        *path = std::path::absolute(dir.join(&*path))?;
        Ok(())
    }

    pub(super) fn check_proof(&self, proof: &SnapshotProof) -> Result<()> {
        ensure!(
            self.verifier_sha256 == proof.verifier_sha256
                && self.expected_vkey == proof.vkey
                && self.rows_per_shard == proof.rows_per_shard
                && self.proof.is_some() == (proof.mode == SnapshotProofMode::Single),
            "NCSP policy differs from the SP1 verifier, program key or coverage mode"
        );
        Ok(())
    }

    pub(super) fn verify(
        &self,
        package: &mut Package,
        settings: &ProtocolSettings,
        policy: &Policy,
        required_history: Option<crate::config::RequiredHistory>,
    ) -> Result<SnapshotProof> {
        let count = if let Some(path) = &self.proof {
            check_file(path)?;
            None
        } else {
            Some(shard_count(
                self.proofs.as_deref().context("missing proof directory")?,
            )?)
        };
        let host = process::Verifier::prepare(&self.verifier_sha256)?;
        let mut cmd = host.command();
        let work = std::path::absolute(host.work.path())?;
        let stream = work.join("state.ncsr");
        let report = work.join("inspect.json");
        if let Some(path) = &self.proof {
            cmd.args(["verify", "--proof"]).arg(path);
        } else {
            cmd.args(["shards", "verify", "--stream"])
                .arg(&stream)
                .arg("--proofs")
                .arg(self.proofs.as_ref().context("missing proof directory")?)
                .arg("--rows-per-shard")
                .arg(
                    self.rows_per_shard
                        .context("missing shard size")?
                        .to_string(),
                );
        }
        let (history, contents) = package.preflight(settings, count.map(|_| stream.as_path()))?;
        if let Some(needed) = required_history {
            needed.check_reads(&history)?;
        }
        policy.check_indexes(&contents.index_digests())?;
        let state = contents.contract_state.clone();
        if let (Some(n), Some(limit)) = (count, self.rows_per_shard) {
            ensure!(
                (n..=n * limit).contains(&state.rows),
                "insufficient or excess NCSP shard proofs"
            );
        } else {
            ensure!(
                state.journal.is_some(),
                "NCSP state exceeds single-proof input limits"
            );
        }
        fs::write(&report, package.proof_report(&history, &contents)?)?;
        if count.is_some() {
            contents.write_input(&stream)?;
        }
        cmd.arg("--report")
            .arg(report)
            .arg("--network")
            .arg(policy.network.to_string())
            .arg("--genesis")
            .arg(&policy.genesis)
            .arg("--block-hash")
            .arg(&policy.block_hash)
            .arg("--trusted-state-root")
            .arg(format!("{}:{}", policy.height, policy.state_root))
            .arg("--expected-vkey")
            .arg(&self.expected_vkey);
        let timeout = Duration::from_secs((180 + 5 * count.unwrap_or_default()).min(6 * 60 * 60));
        tracing::info!(target:"neo::ncsp", height=policy.height, rows=state.rows, shards=?count, "verifying complete SP1 contract-state proof");
        let result = process::run(cmd, timeout)?;
        self.verdict(&result, &state, policy, count)
    }

    fn verdict(
        &self,
        result: &[u8],
        state: &super::super::commitment::StateDigest,
        policy: &Policy,
        count: Option<u64>,
    ) -> Result<SnapshotProof> {
        let mode = if let Some(n) = count {
            let v: ShardVerdict =
                serde_json::from_slice(result).context("decode SP1 shard verdict")?;
            ensure!(
                v.verified
                    && v.scope == SnapshotProofScope::ContractStateOnly
                    && v.vkey == self.expected_vkey
                    && v.root_checked
                    && v.state_root == policy.state_root
                    && v.height == policy.height
                    && v.state_sha256 == state.sha256
                    && v.rows == state.rows
                    && v.shards == n
                    && v.verified_shards == n
                    && v.proven_rows == state.rows
                    && v.generated_shards == 0
                    && v.native_rows == 0,
                "incomplete SP1 proof coverage or mismatched checkpoint"
            );
            SnapshotProofMode::Shards
        } else {
            let v: SingleVerdict = serde_json::from_slice(result).context("decode SP1 verdict")?;
            ensure!(
                v.verified
                    && v.scope == SnapshotProofScope::ContractStateOnly
                    && v.vkey == self.expected_vkey
                    && state.journal.as_ref() == Some(&v.journal),
                "SP1 proof verdict, program key or journal mismatch"
            );
            SnapshotProofMode::Single
        };
        Ok(SnapshotProof {
            scope: SnapshotProofScope::ContractStateOnly,
            mode,
            vkey: self.expected_vkey.clone(),
            verifier_sha256: self.verifier_sha256.clone(),
            proven_rows: state.rows,
            verified_shards: count,
            rows_per_shard: self.rows_per_shard,
        })
    }
}
