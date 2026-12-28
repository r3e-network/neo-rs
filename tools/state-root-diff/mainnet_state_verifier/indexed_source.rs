//! Construct an offline export source. The serving node never opens this
//! workspace while the reference replay or any observer is still running.
use super::{Args, Block, NeoExecutor, offline::OfflineBlockSource};
use anyhow::{Context, Result, ensure};
use neo_primitives::codec::SerializableExtensions;
use serde::Serialize;
use std::{fs, io::Write, path::PathBuf};

pub(super) fn parse_sha256(value: &str) -> Result<String, String> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected 64 hexadecimal digits".into());
    }
    Ok(value.to_ascii_lowercase())
}

#[derive(Debug, Serialize)]
pub(super) struct SourceSummary {
    pub(super) package_sha256: String,
    pub(super) block_hash: String,
    pub(super) state_root: String,
    /// Genesis is matched to the configured block instead.
    pub(super) header_witnesses_checked: u32,
}

pub(super) struct Build {
    pub(super) work: PathBuf,
    ready: PathBuf,
}

impl Build {
    pub(super) fn prepare(
        args: &mut Args,
        source: &mut OfflineBlockSource,
        target: u32,
    ) -> Result<Option<Self>> {
        let Some(root) = &args.indexed_source else {
            return Ok(None);
        };
        ensure!(
            target > 0 && target == source.end && source.start == 0,
            "an indexed source needs the entire package from genesis to a non-genesis tip"
        );
        ensure!(
            args.reference_roots.is_some() && args.receipt_archive.is_some(),
            "an indexed source needs both reference roots and a complete receipt archive"
        );
        ensure!(
            !root.try_exists()?,
            "the indexed source directory already exists"
        );
        source.pin(
            args.package_sha256
                .as_deref()
                .context("missing package SHA-256")?,
        )?;
        // Never reuse a directory. The worker, verifier, audit and all observer
        // stores must refer to this one fresh build, even after a failed run.
        fs::create_dir(root).with_context(|| {
            format!(
                "cannot reserve a new indexed source directory at {}",
                root.display()
            )
        })?;
        let work = root.join(".building");
        fs::create_dir(&work)?;
        args.data_path = work.join("data/mainnet");
        args.audit_path = work.join("verified.jsonl");
        args.disable_empty_block_batch = true;
        Ok(Some(Self {
            work,
            ready: root.join("source"),
        }))
    }

    pub(super) fn publish(self, summary: &str) -> Result<()> {
        ensure!(
            !self.ready.try_exists()?,
            "the index destination already exists"
        );
        fs::File::options()
            .write(true)
            .open(self.work.join("verified.jsonl"))?
            .sync_all()?;
        for (name, content) in [
            ("export.toml", include_str!("export.toml")),
            ("last-run.json", summary),
        ] {
            let mut file = fs::File::create_new(self.work.join(name))?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&self.work, &self.ready)
            .context("cannot publish the completed NCSP export source")
    }
}

/// Check the canonical wire body and consensus header against the actual
/// preceding ledger. The receipt archive and reference roots are checked
/// separately against fresh execution. This adds no entry to the mempool.
pub(super) fn verify_commitment(executor: &NeoExecutor, block: &Block, bytes: &[u8]) -> Result<()> {
    let system = executor.replay_system();
    let height = block.index();
    ensure!(
        block.to_array()? == bytes,
        "noncanonical block at height {height}"
    );
    neo_execution::ledger::verify_block_integrity(block)
        .map_err(|error| anyhow::anyhow!("bad block body at height {height}: {error}"))?;
    if height == 0 {
        let genesis = neo_execution::ledger::create_genesis_block(system.settings());
        ensure!(
            genesis.to_array()? == bytes,
            "unexpected MainNet genesis bytes"
        );
    } else {
        ensure!(
            neo_execution::ledger::verify_header(
                &block.header,
                system.settings(),
                &system.store_cache()
            ),
            "invalid consensus header at height {height}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{offline::OfflineBlockSource, run_offline};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use clap::Parser;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    const GENESIS: &str = "0x58a5157b7e99eeabf631291f1747ec8eb12ab89461cda888492b17a301de81e8";
    const FIRST: &str = "0xa1afcea88ba49958951f6f0d0bfc196cb5c7ac95f4cc84b5b00ac00542f6bb5f";

    fn package() -> (Vec<u8>, Vec<Value>) {
        let blocks: Value =
            serde_json::from_str(include_str!("../../../block_vectors.json")).unwrap();
        let mut bytes = [0_u32.to_le_bytes(), 2_u32.to_le_bytes()].concat();
        let mut receipts = Vec::new();
        for height in 0..=1 {
            let row = &blocks["blocks"][height];
            assert_eq!(row["height"], height);
            let raw = STANDARD.decode(row["hex"].as_str().unwrap()).unwrap();
            bytes.extend((raw.len() as u32).to_le_bytes());
            bytes.extend(raw);
            receipts.push(json!({
                "height": height,
                "block_log": {
                    "blockhash": row["hash"],
                    "executions": [
                        {"trigger":"OnPersist","vmstate":"HALT","gasconsumed":"0","exception":null},
                        {"trigger":"PostPersist","vmstate":"HALT","gasconsumed":"0","exception":null}
                    ]
                }
            }));
        }
        (bytes, receipts)
    }

    #[test]
    fn indexed_source_requires_separate_outputs_and_complete_evidence() {
        let pin = "A1".repeat(32);
        let args = [
            "verify",
            "--indexed-source",
            "out",
            "--offline-package",
            "chain.0.acc",
            "--reference-roots",
            "roots",
            "--receipt-archive",
            "receipts",
            "--package-sha256",
            &pin,
        ];
        assert_eq!(
            Args::try_parse_from(args).unwrap().package_sha256.unwrap(),
            pin.to_ascii_lowercase()
        );
        for i in (1..args.len()).step_by(2) {
            let mut missing = args.to_vec();
            missing.drain(i..i + 2);
            assert!(
                Args::try_parse_from(missing).is_err(),
                "accepted without {}",
                args[i]
            );
        }
        for more in [
            vec!["--data-path", "live"],
            vec!["--audit-path", "existing"],
            vec!["--end", "0", "--offline-run-seconds", "1"],
            vec!["--offline-block-batch"],
            vec!["--repair-offline-audit"],
            vec!["--receipt-samples", "samples"],
        ] {
            assert!(Args::try_parse_from(args.into_iter().chain(more)).is_err());
        }
        for n in [63, 65] {
            assert!(parse_sha256(&"b".repeat(n)).is_err());
        }
        assert!(parse_sha256(&"x".repeat(64)).is_err());
    }

    #[test]
    fn publication_preserves_a_destination_created_during_replay() -> Result<()> {
        let root = tempfile::tempdir()?;
        let work = root.path().join(".building");
        let ready = root.path().join("source");
        fs::create_dir(&work)?;
        fs::write(work.join("verified.jsonl"), b"report")?;
        fs::create_dir(&ready)?;
        fs::write(ready.join("owner"), b"keep")?;
        let build = Build {
            work,
            ready: ready.clone(),
        };
        assert!(build.publish("test").is_err());
        assert_eq!(fs::read(ready.join("owner"))?, b"keep");
        assert!(!ready.join("last-run.json").exists());
        assert!(!ready.join("export.toml").exists());
        Ok(())
    }

    #[test]
    fn replay_digest_covers_in_place_changes_after_preflight() -> Result<()> {
        let (mut bytes, _) = package();
        let pin = format!("{:x}", Sha256::digest(&bytes));
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("chain.0.acc");
        fs::write(&path, &bytes)?;
        let mut reader = OfflineBlockSource::open(&path)?;
        reader.pin(&pin)?;
        reader.read_one()?;
        assert!(reader.check_replay_digest(&pin).is_err());
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, &bytes)?;
        reader.read_one()?;
        assert!(reader.check_replay_digest(&pin).is_err());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_complete_checked_replays_publish_a_source() -> Result<()> {
        for case in ["ok", "pin", "root", "gas", "header", "existing", "partial"] {
            let (mut bytes, mut rows) = package();
            let dir = tempfile::tempdir()?;
            let output = dir.path().join("out");
            let package = dir.path().join("chain.0.acc");
            let roots = dir.path().join("roots.jsonl");
            let receipts = dir.path().join("receipts.jsonl");
            if case == "header" {
                // The first non-genesis timestamp differs from the signed block.
                let genesis_len = u32::from_le_bytes(bytes[8..12].try_into()?) as usize;
                bytes[12 + genesis_len + 4 + 68] ^= 1;
            }
            let mut pin = format!("{:x}", Sha256::digest(&bytes));
            if case == "pin" {
                pin = "0".repeat(64);
            }
            if case == "gas" {
                rows[1]["block_log"]["executions"][0]["gasconsumed"] = json!("1");
            }
            if case == "existing" {
                fs::create_dir(&output)?;
                fs::write(output.join("owned"), "keep")?;
            }
            let tip = if case == "root" { GENESIS } else { FIRST };
            fs::write(
                &roots,
                format!(
                    "{}\n{}\n",
                    json!({"height":0,"roothash":GENESIS}),
                    json!({"height":1,"roothash":tip})
                ),
            )?;
            fs::write(&receipts, format!("{}\n{}\n", rows[0], rows[1]))?;
            fs::write(&package, bytes)?;
            let mut args = Args::try_parse_from([
                "verify",
                "--indexed-source",
                output.to_str().unwrap(),
                "--offline-package",
                package.to_str().unwrap(),
                "--reference-roots",
                roots.to_str().unwrap(),
                "--receipt-archive",
                receipts.to_str().unwrap(),
                "--package-sha256",
                &pin,
                "--batch-durable",
            ])?;
            if case == "partial" {
                args.end = Some(0);
            }
            let run = run_offline(args, &package).await;
            let source = output.join("source");
            if case == "ok" {
                run?;
                let report: Value =
                    serde_json::from_slice(&fs::read(source.join("last-run.json"))?)?;
                assert_eq!(report["indexed_source"]["package_sha256"], pin);
                assert_eq!(report["indexed_source"]["state_root"], FIRST);
                assert_eq!(report["indexed_source"]["header_witnesses_checked"], 1);
                assert_eq!(report["reference_roots_compared"], 2);
                assert_eq!(report["receipt_archive_compared"]["system_receipts"], 4);
                assert_eq!(report["receipts_verified"], false);
                assert!(!output.join(".building").exists());
                assert!(source.join("data/mainnet/mdbx.dat").is_file());
                assert_eq!(
                    fs::read_to_string(source.join("export.toml"))?,
                    include_str!("export.toml")
                );
                let audit = fs::read_to_string(source.join("verified.jsonl"))?;
                assert_eq!(audit.lines().count(), 2);
                for plugin in ["ApplicationLogs", "TokensTracker", "StateReads"] {
                    assert!(source.join("data/Plugins").join(plugin).is_dir());
                }
            } else {
                let error = format!("{:#}", run.unwrap_err());
                assert!(!source.exists(), "{case}: {error}");
                if matches!(case, "root" | "gas" | "header") {
                    let work = output.join(".building");
                    assert!(fs::read(work.join("verified.jsonl"))?.is_empty());
                    assert!(!work.join("last-run.json").exists());
                    assert!(!work.join("export.toml").exists());
                }
                match case {
                    "pin" | "partial" => assert!(!output.exists()),
                    "existing" => assert_eq!(fs::read(output.join("owned"))?, b"keep"),
                    "header" => assert!(error.contains("consensus header"), "{error}"),
                    _ => assert!(error.contains("height 1"), "{case} {error}"),
                }
            }
        }
        Ok(())
    }
}
