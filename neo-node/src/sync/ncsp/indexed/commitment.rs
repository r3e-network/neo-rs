//! Reproducible commitments to logical rows, independent of NCSP frame
//! boundaries and zstd level. Index values retain their store codec. Only
//! plain contract rows enter the optional, separately verifiable NCSJ journal.

use super::format::{Manifest, STORE_COUNT, Section};
use super::*;
use neo_cryptography::Hex;
use neo_system::snapshot_history::{SnapshotIndex, SnapshotIndexDigest, SnapshotSource};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufWriter, Seek, Write};
use tempfile::NamedTempFile;

const HEADER: usize = 120;
const MAX_INPUT: u64 = 8 * 1024 * 1024;
const MAX_ROWS: u64 = 8192;
const STATE_DOMAIN: &[u8] = b"neo-rs:NCSP:contract-state:v1\0";
const SECTION_DOMAIN: &[u8] = b"neo-rs:NCSP:section:v4\0";
const SNAPSHOT_DOMAIN: &[u8] = b"neo-rs:NCSP:contents:v4\0";

enum Capture {
    Input(Vec<u8>),
    Stream(BufWriter<NamedTempFile>),
}

fn stage(path: &Path) -> Result<NamedTempFile> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(NamedTempFile::new_in(parent)?)
}

pub(super) struct Commitments {
    sections: [Sha256; STORE_COUNT],
    state: Sha256,
    state_rows: u64,
    input_size: u64,
    capture: Option<Capture>,
    supported: bool,
}

impl Default for Commitments {
    fn default() -> Self {
        Self {
            sections: Section::ALL.map(|s| {
                Sha256::new()
                    .chain_update(SECTION_DOMAIN)
                    .chain_update([s as u8])
            }),
            state: Sha256::new().chain_update(STATE_DOMAIN),
            state_rows: 0,
            input_size: HEADER as u64,
            capture: None,
            supported: true,
        }
    }
}

#[derive(Serialize)]
pub(super) struct SectionDigest {
    tag: u8,
    rows: u64,
    sha256: String,
}

#[derive(Clone, Serialize)]
pub(super) struct StateDigest {
    pub(super) rows: u64,
    pub(super) sha256: String,
    /// Absent outside the guest's supported limits. This is an expected
    /// public output, never evidence that a proof exists or was verified.
    pub(super) journal: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Contents {
    pub(super) snapshot_id: String,
    sections: [SectionDigest; STORE_COUNT],
    pub(super) contract_state: StateDigest,
    #[serde(skip)]
    input: Option<Capture>,
}

impl Contents {
    /// Preserve the signed package's index digests even when this node did
    /// not enable one of the corresponding services. Empty section digests
    /// cannot serve as evidence of a matching index.
    pub(super) fn index_digests(&self) -> BTreeMap<SnapshotIndex, SnapshotIndexDigest> {
        [
            (SnapshotIndex::ApplicationLogs, Section::Logs),
            (SnapshotIndex::TokensTracker, Section::Tokens),
            (SnapshotIndex::StateReads, Section::Reads),
        ]
        .into_iter()
        .filter_map(|(index, section)| {
            let part = &self.sections[section.index()];
            (part.rows != 0).then(|| {
                (
                    index,
                    SnapshotIndexDigest {
                        rows: part.rows,
                        sha256: part.sha256.clone(),
                    },
                )
            })
        })
        .collect()
    }

    pub(super) fn source(
        &self,
        package_sha256: String,
        operator_key_sha256: String,
    ) -> SnapshotSource {
        SnapshotSource {
            snapshot_id: self.snapshot_id.clone(),
            package_sha256,
            operator_key_sha256,
            contract_state_sha256: self.contract_state.sha256.clone(),
            contract_state_rows: self.contract_state.rows,
            indexes: Some(self.index_digests()),
            assurance: None,
        }
    }

    pub(super) fn write_input(self, path: &Path) -> Result<()> {
        let input = self.input.context(
            "state proof input requires 1..=8192 complete contract rows and at most 8 MiB",
        )?;
        let staged = match input {
            Capture::Input(bytes) => {
                let mut file = stage(path)?;
                file.write_all(&bytes)?;
                file
            }
            Capture::Stream(out) => out
                .into_inner()
                .map_err(std::io::IntoInnerError::into_error)?,
        };
        staged.as_file().sync_all()?;
        staged
            .persist_noclobber(path)
            .context("publish new NCSP state file without replacing an existing file")?;
        // The complete file is now public. A directory sync failure cannot
        // safely be undone by unlinking a path that may have changed owners.
        neo_primitives::durable_fs::sync_parent_directory(path)
            .context("state file published, but syncing the containing directory failed")?;
        Ok(())
    }
}

impl Commitments {
    pub(super) fn capture_state(&mut self) {
        self.capture = Some(Capture::Input(vec![0; HEADER]));
    }

    pub(super) fn stream_state(&mut self, path: &Path) -> Result<()> {
        ensure!(
            !path.try_exists()?,
            "NCSP state stream output already exists"
        );
        let mut out = BufWriter::with_capacity(256 * 1024, stage(path)?);
        // The package only declares the total chain count. The exact contract
        // count is known once all frames and section boundaries have passed.
        out.write_all(&[0; HEADER])?;
        self.capture = Some(Capture::Stream(out));
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        section: Section,
        key: &[u8],
        value: &[u8],
        is_state: bool,
    ) -> Result<()> {
        let key_len = u32::try_from(key.len())?;
        let value_len = u32::try_from(value.len())?;
        let k = key_len.to_le_bytes();
        let v = value_len.to_le_bytes();
        let bytes = [k.as_slice(), v.as_slice(), key, value];
        let digest = &mut self.sections[section.index()];
        for part in bytes {
            digest.update(part);
        }
        if is_state {
            self.state_rows = self
                .state_rows
                .checked_add(1)
                .context("NCSP state count overflow")?;
            self.input_size = self
                .input_size
                .checked_add(8 + u64::from(key_len) + u64::from(value_len))
                .context("NCSP state size overflow")?;
            let valid_row = (4..=neo_mpt::MAX_KEY_LENGTH / 2).contains(&key.len())
                && value.len() <= neo_mpt::MAX_VALUE_LENGTH;
            self.supported &=
                valid_row && self.state_rows <= MAX_ROWS && self.input_size <= MAX_INPUT;
            if !self.supported && matches!(self.capture, Some(Capture::Input(_))) {
                self.capture = None;
            }
            // FrameState already enforces strict key order within and across
            // frames. Preserve the exact subset and bytes fed to the digest.
            if matches!(self.capture, Some(Capture::Stream(_))) {
                ensure!(valid_row, "contract row exceeds NCSR v1 limits");
            }
            for part in bytes {
                self.state.update(part);
                match &mut self.capture {
                    Some(Capture::Input(out)) => out.extend_from_slice(part),
                    Some(Capture::Stream(out)) => out.write_all(part)?,
                    None => {}
                }
            }
        }
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        manifest: &Manifest,
        counts: [u64; STORE_COUNT],
    ) -> Result<Contents> {
        let h = &manifest.history;
        let canonical = serde_json::to_vec(manifest)?;
        let mut snapshot = Sha256::new()
            .chain_update(SNAPSHOT_DOMAIN)
            .chain_update((canonical.len() as u32).to_le_bytes())
            .chain_update(canonical);
        let mut hashes = self.sections.into_iter();
        let sections = Section::ALL.map(|s| {
            let tag = s as u8;
            let count = counts[s.index()];
            let digest = hashes
                .next()
                .expect("one hasher per section")
                .chain_update(count.to_le_bytes())
                .finalize();
            snapshot.update([tag]);
            snapshot.update(count.to_le_bytes());
            snapshot.update(digest);
            SectionDigest {
                tag,
                rows: count,
                sha256: Hex::encode(digest),
            }
        });
        let digest = self
            .state
            .chain_update(self.state_rows.to_le_bytes())
            .finalize();
        let streaming = matches!(self.capture, Some(Capture::Stream(_)));
        ensure!(
            !streaming || self.state_rows != 0,
            "NCSR requires contract state rows"
        );
        let journal = if (self.supported || streaming) && self.state_rows != 0 {
            let mut bytes = Vec::with_capacity(HEADER + 32);
            bytes.extend_from_slice(b"NCSI\x01\0\0\0");
            bytes.extend_from_slice(&h.network.to_le_bytes());
            bytes.extend_from_slice(&manifest.genesis.parse::<UInt256>()?.to_array());
            bytes.extend_from_slice(&h.height.to_le_bytes());
            bytes.extend_from_slice(&h.block_hash.parse::<UInt256>()?.to_array());
            bytes.extend_from_slice(&h.state_root.parse::<UInt256>()?.to_array());
            bytes.extend_from_slice(&self.state_rows.to_le_bytes());
            match &mut self.capture {
                Some(Capture::Input(out)) => out[..HEADER].copy_from_slice(&bytes),
                Some(Capture::Stream(out)) => {
                    out.rewind()?;
                    out.write_all(b"NCSR")?;
                    out.write_all(&bytes[4..])?;
                }
                None => {}
            }
            self.supported.then(|| {
                bytes[..4].copy_from_slice(b"NCSJ");
                bytes.extend_from_slice(&digest);
                Hex::encode(bytes)
            })
        } else {
            self.capture = None;
            None
        };
        Ok(Contents {
            snapshot_id: Hex::encode(snapshot.finalize()),
            sections,
            contract_state: StateDigest {
                rows: self.state_rows,
                sha256: Hex::encode(digest),
                journal,
            },
            input: self.capture,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn manifest() -> Manifest {
        Manifest {
            genesis: UInt256::from([10; 32]).to_string(),
            history: SnapshotHistory {
                version: format::VERSION,
                network: 7,
                height: 9,
                ledger_from: 1,
                block_hash: UInt256::from([3; 32]).to_string(),
                state_root: UInt256::from([5; 32]).to_string(),
                full_state: false,
                compact_through: None,
                application_logs: None,
                tokens_tracker: None,
                state_reads: None,
                source: None,
            },
        }
    }
    #[test]
    fn state_journal_excludes_ledger_and_log_rows_while_package_id_binds_them() {
        let digest = |log: &[u8], ledger: &[u8], state: &[u8], network: u32| {
            let mut digests = Commitments::default();
            digests.capture_state();
            digests
                .observe(Section::Chain, &[1, 0, 0, 0], state, true)
                .unwrap();
            digests
                .observe(Section::Chain, &(-4i32).to_le_bytes(), ledger, false)
                .unwrap();
            digests.observe(Section::Logs, &[1], log, false).unwrap();
            let mut m = manifest();
            m.history.network = network;
            digests.finish(&m, [2, 1, 0, 0]).unwrap()
        };
        let a = digest(b"log", b"tx", b"", 7);
        for b in [
            digest(b"different", b"tx", b"", 7),
            digest(b"log", b"x", b"", 7),
        ] {
            assert_eq!(a.contract_state.journal, b.contract_state.journal);
            assert_ne!(a.snapshot_id, b.snapshot_id);
        }
        for b in [
            digest(b"log", b"tx", b"1", 7),
            digest(b"log", b"tx", b"", 8),
        ] {
            assert_ne!(a.contract_state.journal, b.contract_state.journal);
            assert_ne!(a.snapshot_id, b.snapshot_id);
        }
    }

    #[test]
    fn state_inputs_use_mpt_limits_including_native_storage() {
        for (key_len, value_len, ok) in [
            (68, 65_535, true),
            (73, 65_543, true),
            (81, 0, true),
            (81, 131_076, true),
            (82, 0, false),
            (68, 131_077, false),
        ] {
            let mut d = Commitments::default();
            d.capture_state();
            let mut key = vec![1; key_len];
            key[..4].copy_from_slice(&(-12i32).to_le_bytes());
            key[4] = if value_len == 65_543 { 1 } else { 2 };
            d.observe(Section::Chain, &key, &vec![1; value_len], true)
                .unwrap();
            let report = d.finish(&manifest(), [1, 0, 0, 0]).unwrap();
            assert_eq!(report.contract_state.journal.is_some(), ok);
            assert_eq!(report.input.is_some(), ok);
        }
    }

    #[test]
    fn an_oversized_state_never_emits_a_partial_proof_input() {
        for n in [0, 1, MAX_ROWS - 1, MAX_ROWS, MAX_ROWS + 1] {
            let mut d = Commitments::default();
            d.capture_state();
            for k in 0..n {
                d.observe(Section::Chain, &k.to_be_bytes(), &[], true)
                    .unwrap();
            }
            let result = d.finish(&manifest(), [n, 0, 0, 0]).unwrap();
            assert_eq!(result.contract_state.rows, n);
            assert_eq!(
                result.contract_state.journal.is_some(),
                (1..=MAX_ROWS).contains(&n)
            );
            assert_eq!(
                result.input.is_some(),
                result.contract_state.journal.is_some()
            );
        }
    }

    #[test]
    fn state_stream_preserves_all_rows_beyond_each_proof_limit() {
        use std::io::{BufReader, Read};
        let dir = tempfile::tempdir().unwrap();
        for (count, size) in [(MAX_ROWS + 1, 0), (64, neo_mpt::MAX_VALUE_LENGTH)] {
            let path = dir.path().join(format!("{count}.ncsr"));
            let mut streamed = Commitments::default();
            streamed.stream_state(&path).unwrap();
            let mut bounded = Commitments::default();
            bounded.capture_state();
            let value = vec![7; size];
            for row in 0..count {
                let key = row.to_be_bytes();
                for digest in [&mut streamed, &mut bounded] {
                    digest.observe(Section::Chain, &key, &value, true).unwrap();
                }
            }
            let finish = |d: Commitments| d.finish(&manifest(), [count, 0, 0, 0]).unwrap();
            let streamed = finish(streamed);
            let bounded = finish(bounded);
            assert!(bounded.input.is_none());
            assert!(streamed.contract_state.journal.is_none());
            assert_eq!(
                serde_json::to_value(&streamed).unwrap(),
                serde_json::to_value(&bounded).unwrap()
            );
            assert!(!path.exists());
            streamed.write_input(&path).unwrap();

            let mut input = BufReader::new(File::open(path).unwrap());
            let mut header = [0; HEADER];
            input.read_exact(&mut header).unwrap();
            assert_eq!(&header[..8], b"NCSR\x01\0\0\0");
            assert_eq!(&header[112..], &count.to_le_bytes());
            let mut body = vec![0; size];
            for row in 0..count {
                let mut prefix = [0; 16];
                input.read_exact(&mut prefix).unwrap();
                assert_eq!(&prefix[..4], &8u32.to_le_bytes());
                assert_eq!(&prefix[4..8], &(size as u32).to_le_bytes());
                assert_eq!(&prefix[8..], &row.to_be_bytes());
                input.read_exact(&mut body).unwrap();
                assert_eq!(body, value);
            }
            assert_eq!(input.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn state_stream_rejects_unrepresentable_rows_and_never_replaces_a_late_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.ncsr");
        let begin = || {
            let mut d = Commitments::default();
            d.stream_state(&path).unwrap();
            d
        };
        for (key_len, value_len) in [(0, 0), (3, 1), (82, 0), (4, 131_077)] {
            assert!(
                begin()
                    .observe(Section::Chain, &vec![0; key_len], &vec![0; value_len], true)
                    .is_err()
            );
        }
        for (count, bytes) in [(u64::MAX, HEADER as u64), (1, u64::MAX)] {
            let mut overflow = begin();
            overflow.state_rows = count;
            overflow.input_size = bytes;
            assert!(
                overflow
                    .observe(Section::Chain, &[1; 4], &[], true)
                    .is_err()
            );
        }
        assert!(begin().finish(&manifest(), [0; 4]).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        let mut d = begin();
        d.observe(Section::Chain, &[1; 81], &[], true).unwrap();
        let contents = d.finish(&manifest(), [1, 0, 0, 0]).unwrap();
        std::fs::write(&path, b"existing").unwrap();
        assert!(contents.write_input(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
