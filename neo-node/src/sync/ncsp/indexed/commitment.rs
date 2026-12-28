//! Reproducible commitments to logical rows, independent of NCSP frame
//! boundaries and zstd level. Index values retain their store codec. Only
//! plain contract rows enter the optional, separately verifiable NCSJ journal.

use super::format::{Manifest, STORE_COUNT, Section};
use super::*;
use neo_cryptography::Hex;
use neo_system::snapshot_history::SnapshotSource;
use serde::Serialize;
use sha2::{Digest, Sha256};

const HEADER: usize = 120;
const MAX_INPUT: usize = 8 * 1024 * 1024;
const MAX_ROWS: u64 = 8192;
const STATE_DOMAIN: &[u8] = b"neo-rs:NCSP:contract-state:v1\0";
const SECTION_DOMAIN: &[u8] = b"neo-rs:NCSP:section:v4\0";
const SNAPSHOT_DOMAIN: &[u8] = b"neo-rs:NCSP:contents:v4\0";

pub(super) struct Commitments {
    sections: [Sha256; STORE_COUNT],
    state: Sha256,
    state_rows: u64,
    input_size: usize,
    capture: Option<Vec<u8>>,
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
            input_size: HEADER,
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

#[derive(Serialize)]
pub(super) struct StateDigest {
    pub(super) rows: u64,
    pub(super) sha256: String,
    /// Absent outside the guest's supported limits. This is an expected
    /// public output, never evidence that a proof exists or was verified.
    journal: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Contents {
    pub(super) snapshot_id: String,
    sections: [SectionDigest; STORE_COUNT],
    contract_state: StateDigest,
    #[serde(skip)]
    input: Option<Vec<u8>>,
}

impl Contents {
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
        }
    }

    pub(super) fn write_input(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        let input = self.input.as_ref().context(
            "state proof input requires 1..=8192 complete contract rows and at most 8 MiB",
        )?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged.write_all(input)?;
        staged.as_file().sync_all()?;
        staged
            .persist_noclobber(path)
            .context("publish new NCSP state proof input without replacing an existing file")?;
        neo_primitives::durable_fs::sync_parent_directory(path)?;
        Ok(())
    }
}

impl Commitments {
    pub(super) fn capture_state(&mut self) {
        self.capture = Some(vec![0; HEADER]);
    }

    pub(super) fn observe(&mut self, section: Section, key: &[u8], value: &[u8], is_state: bool) {
        // Row limits are enforced by the bounded frame codec.
        let k = (key.len() as u32).to_le_bytes();
        let v = (value.len() as u32).to_le_bytes();
        let bytes = [k.as_slice(), v.as_slice(), key, value];
        let digest = &mut self.sections[section.index()];
        for part in bytes {
            digest.update(part);
        }
        if is_state {
            self.state_rows += 1;
            self.input_size = self.input_size.saturating_add(8 + key.len() + value.len());
            if self.state_rows > MAX_ROWS
                || self.input_size > MAX_INPUT
                || key.len() > neo_mpt::MAX_KEY_LENGTH / 2
                || value.len() > neo_mpt::MAX_VALUE_LENGTH
            {
                self.supported = false;
                self.capture = None;
            }
            for part in bytes {
                self.state.update(part);
                if let Some(out) = &mut self.capture {
                    out.extend_from_slice(part);
                }
            }
        }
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
        let journal = if self.supported && self.state_rows != 0 {
            let mut bytes = Vec::with_capacity(HEADER + 32);
            bytes.extend_from_slice(b"NCSI\x01\0\0\0");
            bytes.extend_from_slice(&h.network.to_le_bytes());
            bytes.extend_from_slice(&manifest.genesis.parse::<UInt256>()?.to_array());
            bytes.extend_from_slice(&h.height.to_le_bytes());
            bytes.extend_from_slice(&h.block_hash.parse::<UInt256>()?.to_array());
            bytes.extend_from_slice(&h.state_root.parse::<UInt256>()?.to_array());
            bytes.extend_from_slice(&self.state_rows.to_le_bytes());
            if let Some(input) = self.capture.as_mut() {
                input[..HEADER].copy_from_slice(&bytes);
            }
            bytes[..4].copy_from_slice(b"NCSJ");
            bytes.extend_from_slice(&digest);
            Some(Hex::encode(bytes))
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
            digests.observe(Section::Chain, &[1, 0, 0, 0], state, true);
            digests.observe(Section::Chain, &(-4i32).to_le_bytes(), ledger, false);
            digests.observe(Section::Logs, &[1], log, false);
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
            d.observe(Section::Chain, &key, &vec![1; value_len], true);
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
                d.observe(Section::Chain, &k.to_be_bytes(), &[], true);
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
}
