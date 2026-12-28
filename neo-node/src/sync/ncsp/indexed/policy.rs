//! Local receiver policy for an exact signed v4 package. It is never read
//! from the archive, an RPC, the download catalog or an inspection report.

mod sp1;

#[cfg(test)]
mod tests;

use super::{VERSION, format::Manifest, package::Package};
use crate::config::{FastSyncSection, NodeConfig, RequiredHistory};
use crate::sync::ncsp::resolve_trusted_state_root;
use anyhow::{Context, Result, ensure};
use neo_cryptography::Hex;
use neo_protocol::ProtocolSettings;
use neo_system::snapshot_history::{
    SnapshotAssurance, SnapshotHistory, SnapshotIndex, SnapshotIndexDigest, SnapshotProof,
    SnapshotRootAuthority, SnapshotSource,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const SCHEMA: &str = "neo-rs.ncsp.policy.v1";
const MAX_BYTES: u64 = 64 * 1024;

type Pins = BTreeMap<SnapshotIndex, String>;

/// Missing optional fields retain defaults. Explicit nulls are errors, so a
/// malformed proof requirement cannot turn into an unproven import.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn unique_indexes<'de, D: Deserializer<'de>>(d: D) -> Result<Pins, D::Error> {
    struct Unique;

    impl<'de> serde::de::Visitor<'de> for Unique {
        type Value = Pins;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique NCSP index pins")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Pins, A::Error> {
            let mut pins = Pins::new();
            while let Some((index, digest)) = map.next_entry()? {
                if pins.insert(index, digest).is_some() {
                    return Err(serde::de::Error::custom("duplicate NCSP index pin"));
                }
            }
            Ok(pins)
        }
    }
    d.deserialize_map(Unique)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    schema: String,
    pub(super) root_authority: SnapshotRootAuthority,
    network: u32,
    genesis: String,
    height: u32,
    block_hash: String,
    state_root: String,
    package_sha256: String,
    operator_key_sha256: String,
    #[serde(deserialize_with = "unique_indexes")]
    expected_indexes: Pins,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    sp1: Option<sp1::Requirement>,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && value.bytes().any(|b| b != b'0')
}

fn hash(value: &str) -> bool {
    value.strip_prefix("0x").is_some_and(digest)
}

pub(crate) fn check_local_policy(config: &NodeConfig, work_dir: &Path) -> Result<()> {
    if config.fast_sync.require_history.is_some() {
        super::Requirements::from_config(config, &config.protocol_settings())?;
    }
    if let Some(policy) = Policy::load(&config.fast_sync, work_dir)? {
        policy.check_chain(&config.protocol_settings())?;
    }
    Ok(())
}

impl Policy {
    pub(super) fn load(settings: &FastSyncSection, work_dir: &Path) -> Result<Option<Self>> {
        let Some(path) = &settings.ncsp_policy else {
            return Ok(None);
        };
        settings.validate_package_pin()?;
        let path = work_dir.join(path);
        let mut policy = Self::read(&path).context("read local NCSP policy")?;
        let root = resolve_trusted_state_root(None, settings.trusted_state_root.as_deref())?
            .context("NCSP policy requires a trusted state root")?;
        ensure!(
            settings
                .package_sha256
                .is_some_and(|p| Hex::encode(p) == policy.package_sha256)
                && root.0 == policy.height
                && root.1.to_string() == policy.state_root,
            "NCSP policy conflicts with the required package SHA-256 or trusted state root"
        );
        if let Some(sp1) = &mut policy.sp1 {
            sp1.resolve(path.parent().context("NCSP policy requires a filename")?)?;
        }
        Ok(Some(policy))
    }

    fn read(path: &Path) -> Result<Self> {
        ensure!(path.is_file(), "NCSP policy must be a local file");
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_BYTES,
            "NCSP policy exceeds 64 KiB"
        );
        let policy: Self = serde_json::from_slice(&bytes).context("decode NCSP policy JSON")?;
        policy.validate()?;
        Ok(policy)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.schema == SCHEMA, "unsupported NCSP policy schema");
        ensure!(
            self.height != 0
                && hash(&self.genesis)
                && hash(&self.block_hash)
                && hash(&self.state_root)
                && digest(&self.package_sha256)
                && digest(&self.operator_key_sha256)
                && self.expected_indexes.values().all(|v| digest(v)),
            "NCSP policy requires a non-genesis height and canonical nonzero hashes"
        );
        Ok(())
    }

    fn check_chain(&self, settings: &ProtocolSettings) -> Result<()> {
        ensure!(
            self.network == settings.network
                && self.genesis
                    == neo_execution::ledger::create_genesis_block(settings)
                        .hash()
                        .to_string(),
            "NCSP policy belongs to another network or genesis"
        );
        Ok(())
    }

    fn check_identity(&self, history: &SnapshotHistory, file: &str, operator: &str) -> Result<()> {
        ensure!(
            history.version == VERSION
                && self.network == history.network
                && self.height == history.height
                && self.block_hash == history.block_hash
                && self.state_root == history.state_root
                && self.package_sha256 == file
                && self.operator_key_sha256 == operator,
            "NCSP policy checkpoint, package or operator key mismatch"
        );
        Ok(())
    }

    pub(super) fn check_package(&self, package: &Package) -> Result<()> {
        ensure!(
            self.genesis == package.manifest.genesis,
            "NCSP policy genesis mismatch"
        );
        self.check_identity(
            &package.manifest.history,
            &Hex::encode(package.digest),
            &package.key_sha256,
        )
    }

    pub(super) fn check_indexes(
        &self,
        actual: &BTreeMap<SnapshotIndex, SnapshotIndexDigest>,
    ) -> Result<()> {
        for (name, pin) in &self.expected_indexes {
            ensure!(
                actual
                    .get(name)
                    .is_some_and(|i| i.rows != 0 && &i.sha256 == pin),
                "NCSP policy {name:?} section missing or SHA-256 mismatch"
            );
        }
        Ok(())
    }

    pub(super) fn proof_required(&self) -> bool {
        self.sp1.is_some()
    }

    /// Run any requested proof over a local decode before prepare_import.
    /// Both passes read the same file handle and measure the signed bytes.
    pub(super) fn verify(
        policy: Option<&Self>,
        package: &mut Package,
        settings: &ProtocolSettings,
        history: Option<RequiredHistory>,
    ) -> Result<Option<SnapshotProof>> {
        if let Some(policy) = policy {
            policy.check_package(package)?;
            if let Some(required) = &policy.sp1 {
                return required
                    .verify(package, settings, policy, history)
                    .map(Some);
            }
        }
        // A read-coverage requirement and any digest pins share one pass,
        // including on the default, witnessed path without a policy file.
        if policy.is_some_and(|p| !p.expected_indexes.is_empty())
            || history.is_some_and(|h| h.state_reads_from.is_some())
        {
            let indexes = package.preflight_indexes(settings, history)?;
            if let Some(policy) = policy {
                policy.check_indexes(&indexes)?;
            }
        }
        Ok(None)
    }

    pub(super) fn evidence(
        &self,
        source: &SnapshotSource,
        rpc_origins: u32,
        state_validator_witness: bool,
        proof: Option<SnapshotProof>,
    ) -> Result<SnapshotAssurance> {
        self.check_indexes(
            source
                .indexes
                .as_ref()
                .context("missing indexed NCSP digests")?,
        )?;
        self.check_proof(proof.as_ref())?;
        Ok(SnapshotAssurance {
            root_authority: self.root_authority,
            state_validator_witness,
            rpc_origins,
            matched_indexes: self.expected_indexes.keys().copied().collect(),
            proof,
        })
    }

    fn check_proof(&self, proof: Option<&SnapshotProof>) -> Result<()> {
        if let Some(required) = &self.sp1 {
            required.check_proof(proof.context("NCSP policy requires a verified SP1 receipt")?)?;
        }
        Ok(())
    }
}

/// Completed imports do not require the original file, proof inputs, RPC
/// access or verifier on restart. The recorded checks must cover the policy.
pub(in crate::sync) fn check_installed_policy(
    settings: &FastSyncSection,
    chain: &ProtocolSettings,
    history: &SnapshotHistory,
) -> Result<()> {
    if let Some(needed) = settings.require_history {
        needed.check_installed(history)?;
    }
    let Some(policy) = Policy::load(settings, Path::new(""))? else {
        return Ok(());
    };
    policy.check_chain(chain)?;
    let source = history
        .source
        .as_ref()
        .context("NCSP policy requires a recorded source")?;
    source.validate().map_err(anyhow::Error::msg)?;
    policy.check_identity(history, &source.package_sha256, &source.operator_key_sha256)?;
    let receipt = source
        .assurance
        .as_ref()
        .context("missing installed NCSP policy receipt")?;
    ensure!(
        policy.root_authority == receipt.root_authority,
        "installed NCSP policy root authority differs from the requested policy"
    );
    policy.check_indexes(
        source
            .indexes
            .as_ref()
            .context("missing installed NCSP index digests")?,
    )?;
    ensure!(
        policy
            .expected_indexes
            .keys()
            .all(|index| receipt.matched_indexes.contains(index)),
        "installed NCSP policy did not check all requested indexes at import"
    );
    policy.check_proof(receipt.proof.as_ref())
}

/// Create an explicit checkpoint policy only after the operator has supplied
/// independent anchors. Do not copy unapproved index pins from the package.
pub(super) fn write_checkpoint(
    path: &Path,
    manifest: &Manifest,
    pins: &crate::cli::InspectPins,
    target: &crate::cli::InspectTarget,
    operator_key_sha256: &str,
) -> Result<()> {
    let (height, root) = resolve_trusted_state_root(target.trusted_state_root.as_deref(), None)?
        .context("--write-checkpoint-policy requires an independent --trusted-state-root")?;
    let policy = Policy {
        schema: SCHEMA.into(),
        root_authority: SnapshotRootAuthority::PinnedCheckpoint,
        network: manifest.history.network,
        genesis: manifest.genesis.clone(),
        height,
        block_hash: pins
            .expect_block_hash
            .clone()
            .context("missing --expect-block-hash")?,
        state_root: root.to_string(),
        package_sha256: Hex::encode(pins.expect_sha256.context("missing --expect-sha256")?),
        operator_key_sha256: operator_key_sha256.to_owned(),
        expected_indexes: pins.expect_index.iter().cloned().collect(),
        sp1: None,
    };
    policy.validate()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut staged, &policy)?;
    writeln!(staged)?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(path)
        .context("publish NCSP policy without replacing an existing file")?;
    neo_primitives::durable_fs::sync_parent_directory(path)?;
    Ok(())
}
