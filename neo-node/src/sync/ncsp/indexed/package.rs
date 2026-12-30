//! Shared signed-package reader for import and offline inspection.
//! Compare the bytes consumed by the decoder with the signed file digest
//! again before publishing any output or clearing the import sentinel.

mod receiver;
pub(crate) use receiver::load_target;

use super::commitment::Contents;
use super::format::{FrameState, Manifest, Rows, STORE_COUNT, Section};
use super::records::Audit;
use super::*;
use crate::sync::ncsp::{detached_signature, v3::frame_reader::for_each_frame};
use neo_cryptography::{Hex, pqc::ML_DSA_65_PUBLIC_KEY_LEN};
use neo_system::snapshot_history::{SnapshotIndex, SnapshotIndexDigest};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, BufReader, Read, Seek};

struct MeasuredFile {
    file: File,
    hash: Sha256,
}

impl Read for MeasuredFile {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(out)?;
        self.hash.update(&out[..n]);
        Ok(n)
    }
}

pub(super) struct Package {
    pub(super) manifest: Manifest,
    pub(super) counts: [u64; STORE_COUNT],
    pub(super) digest: [u8; 32],
    pub(super) key_sha256: String,
    reader: BufReader<MeasuredFile>,
}

impl Package {
    pub(super) fn open(
        path: &Path,
        sig: &Path,
        key: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
    ) -> Result<Self> {
        let mut file = File::open(path)?;
        let digest = detached_signature::verify_open_package(&file, sig, key)?;
        file.rewind()?;
        let mut reader = BufReader::with_capacity(
            8 * 1024 * 1024,
            MeasuredFile {
                file,
                hash: Sha256::new(),
            },
        );
        let (manifest, counts) = Manifest::read_header(&mut reader)?;
        Ok(Self {
            manifest,
            counts,
            digest,
            key_sha256: Hex::encode(Sha256::digest(key)),
            reader,
        })
    }

    pub(super) fn check_chain(&self, network: u32, genesis: UInt256) -> Result<()> {
        ensure!(
            self.manifest.genesis == genesis.to_string()
                && self.manifest.history.network == network,
            "wrong network or genesis for indexed NCSP"
        );
        Ok(())
    }

    fn decode(&mut self, audit: Audit) -> Result<(SnapshotHistory, Contents)> {
        let audit = self.scan(audit, |_, _| Ok(()))?;
        let mut history = self.manifest.history.clone();
        let contents = audit
            .finish(&mut history, None)?
            .finish(&self.manifest, self.counts)?;
        Ok((history, contents))
    }

    /// Native policy pins cover secondary indexes only. Consume the signed
    /// chain bytes and frame tags without allocating millions of decoded rows
    /// twice. The normal restore still decodes and audits every primary row.
    pub(super) fn preflight_indexes(
        &mut self,
        settings: &ProtocolSettings,
        required: Option<crate::config::RequiredHistory>,
    ) -> Result<BTreeMap<SnapshotIndex, SnapshotIndexDigest>> {
        use crate::sync::ncsp::state_snapshot::bootstrap::read_compressed_frame_into;
        use std::io::BufRead;

        let mut saw_chain = false;
        let mut scratch = Vec::new();
        while self.reader.fill_buf()?.first() == Some(&(Section::Chain as u8)) {
            self.reader.consume(1);
            let (kind, size) = read_compressed_frame_into(&mut self.reader, &mut scratch)?;
            ensure!(
                kind == 0 && size > 0 && !scratch.is_empty(),
                "invalid indexed NCSP chain frame"
            );
            saw_chain = true;
        }
        ensure!(saw_chain, "missing indexed NCSP chain frames");
        let mut counts = self.counts;
        counts[Section::Chain.index()] = 0;
        let audit = self.scan_sections(
            counts,
            Audit::for_chain(settings, self.manifest.history.height),
            |_, _| Ok(()),
        )?;
        let mut history = self.manifest.history.clone();
        // Do not expose a snapshot ID or state digest from this partial decode.
        let indexes = audit
            .finish_indexes(&mut history)?
            .finish(&self.manifest, counts)?
            .index_digests();
        if let Some(needed) = required {
            needed.check_reads(&history)?;
        }
        self.rewind_after_preflight()?;
        Ok(indexes)
    }

    /// Verify before any store can be changed. Keep the signed handle open.
    /// Re-read and measure the complete package again during actual restore.
    pub(super) fn preflight(
        &mut self,
        settings: &ProtocolSettings,
        stream: Option<&Path>,
    ) -> Result<(SnapshotHistory, Contents)> {
        let mut audit = Audit::for_chain(settings, self.manifest.history.height);
        if let Some(path) = stream {
            audit.digests.stream_state(path)?;
        }
        let checked = self.decode(audit)?;
        self.rewind_after_preflight()?;
        Ok(checked)
    }

    fn rewind_after_preflight(&mut self) -> Result<()> {
        // scan consumed the complete frame stream and checked EOF. Do not
        // seek through a live read-ahead buffer or hash prefetched bytes twice.
        ensure!(self.reader.buffer().is_empty(), "unconsumed NCSP input");
        let reader = self.reader.get_mut();
        reader.file.rewind()?;
        reader.hash = Sha256::new();
        let (manifest, counts) = Manifest::read_header(&mut self.reader)?;
        ensure!(
            self.manifest == manifest && self.counts == counts,
            "NCSP header changed after preflight"
        );
        Ok(())
    }

    pub(super) fn scan(
        &mut self,
        audit: Audit,
        apply: impl FnMut(Section, Rows) -> Result<()>,
    ) -> Result<Audit> {
        self.scan_sections(self.counts, audit, apply)
    }

    fn scan_sections(
        &mut self,
        counts: [u64; STORE_COUNT],
        mut audit: Audit,
        mut apply: impl FnMut(Section, Rows) -> Result<()>,
    ) -> Result<Audit> {
        let mut frames = FrameState::new(counts);
        for_each_frame(&mut self.reader, |tag, kind, raw| {
            let (section, rows) = frames.decode(tag, kind, &raw)?;
            drop(raw);
            for (key, value) in &rows {
                audit.observe(&self.manifest, section, key, value)?;
            }
            apply(section, rows)
        })?;
        frames.finish()?;
        let actual: [u8; 32] = self.reader.get_ref().hash.clone().finalize().into();
        ensure!(
            actual == self.digest,
            "NCSP package changed during verification"
        );
        Ok(audit)
    }
}

#[derive(serde::Serialize)]
struct Inspection<'a> {
    schema: &'static str,
    package_sha256: String,
    operator_key_sha256: &'a str,
    genesis: &'a str,
    history: &'a SnapshotHistory,
    #[serde(flatten)]
    contents: &'a Contents,
    checks: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<receiver::Receiver>,
}

fn inspection_checks() -> serde_json::Value {
    serde_json::json!({
        "operator_signature":"ML-DSA-65",
        "records_checked":true,
        "ledger_checked":false,
        "archive_links_checked":false,
        "state_root_verified":false,
        "execution_replayed":false,
        "proof_verified":false
    })
}

impl Package {
    pub(super) fn proof_report(
        &self,
        history: &SnapshotHistory,
        contents: &Contents,
    ) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&Inspection {
            schema: "neo-rs.ncsp.inspect.v1",
            package_sha256: Hex::encode(self.digest),
            operator_key_sha256: &self.key_sha256,
            genesis: &self.manifest.genesis,
            history,
            contents,
            checks: inspection_checks(),
            target: None,
        })?)
    }
}

pub(in crate::sync::ncsp) fn inspect(
    path: &Path,
    sig: &Path,
    key: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
    pins: &crate::cli::InspectPins,
    state_input: Option<&Path>,
    state_stream: Option<&Path>,
    target: &crate::cli::InspectTarget,
) -> Result<serde_json::Value> {
    ensure!(
        state_input.is_none() || state_stream.is_none(),
        "--state-input and --state-stream cannot be combined"
    );
    ensure!(
        pins.write_checkpoint_policy.is_none() || (state_input.is_none() && state_stream.is_none()),
        "write only one NCSP inspection artifact at a time"
    );
    let mut expected = std::collections::BTreeMap::new();
    for (index, pin) in &pins.expect_index {
        ensure!(
            expected.insert(*index, pin).is_none(),
            "duplicate --expect-index for {index:?}"
        );
    }
    let mut package = Package::open(path, sig, key)?;
    ensure!(
        pins.expect_sha256.is_none_or(|pin| pin == package.digest),
        "indexed NCSP package SHA-256 mismatch"
    );
    if let Some(hash) = &pins.expect_block_hash {
        ensure!(
            hash == &package.manifest.history.block_hash,
            "indexed NCSP block hash mismatch"
        );
    }
    let (mut audit, receiver) = receiver::check(target, &package, pins)?;
    if state_input.is_some() {
        audit.digests.capture_state();
    } else if let Some(path) = state_stream {
        audit.digests.stream_state(path)?;
    }
    let (history, contents) = package.decode(audit)?;
    if let Some(needed) = receiver.as_ref().and_then(|r| r.require_history) {
        needed.check_reads(&history)?;
    }
    if let Some(policy) = receiver.as_ref().and_then(|r| r.policy.as_ref()) {
        policy.check_indexes(&contents.index_digests())?;
    }
    if let Some(expected) = pins.expect_id.as_deref() {
        ensure!(
            contents.snapshot_id.eq_ignore_ascii_case(expected),
            "indexed NCSP snapshot ID mismatch"
        );
    }
    let mut checks = inspection_checks();
    if !expected.is_empty() {
        let actual = contents.index_digests();
        for (index, pin) in &expected {
            let section = actual
                .get(index)
                .with_context(|| format!("missing {index:?} section for --expect-index"))?;
            ensure!(
                &section.sha256 == *pin,
                "indexed NCSP {index:?} SHA-256 mismatch"
            );
        }
        checks["indexes_matched"] = serde_json::to_value(expected.keys().collect::<Vec<_>>())?;
    }
    let report = Inspection {
        schema: "neo-rs.ncsp.inspect.v1",
        package_sha256: Hex::encode(package.digest),
        operator_key_sha256: &package.key_sha256,
        genesis: &package.manifest.genesis,
        history: &history,
        contents: &contents,
        target: receiver,
        checks,
    };
    let result = serde_json::to_value(report)?;
    if let Some(path) = state_input.or(state_stream) {
        contents.write_input(path)?;
    }
    if let Some(path) = &pins.write_checkpoint_policy {
        policy::write_checkpoint(path, &package.manifest, pins, target, &package.key_sha256)?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_preflight_matches_full_scan_and_rechecks_the_complete_file() {
        let (source, unused, key, path, _dir) = crate::sync::ncsp::download_fixture();
        let settings = source.settings();
        let open =
            || Package::open(&path, &path.with_extension("ncsp.sig"), key.public_key()).unwrap();
        let mut package = open();
        let (_, full) = package.preflight(settings, None).unwrap();
        let indexes = package.preflight_indexes(settings, None).unwrap();
        assert_eq!(indexes.len(), 3);
        assert_eq!(indexes, full.index_digests());
        // Both preflights rewind the same handle. The restore must still see
        // every chain row and the original logical checkpoint.
        let audit = Audit::for_chain(settings, package.manifest.history.height);
        let (_, restored) = package.decode(audit).unwrap();
        assert_eq!(restored.snapshot_id, full.snapshot_id);
        assert_eq!(restored.contract_state.sha256, full.contract_state.sha256);
        assert_ne!(restored.contract_state.rows, 0);

        let mut changed = open();
        changed.digest[0] ^= 1;
        let error = changed.preflight_indexes(settings, None).unwrap_err();
        assert!(
            error.to_string().contains("changed during verification"),
            "{error:#}"
        );
        let mut incomplete = open();
        incomplete.counts[Section::Reads.index()] += 1;
        let error = incomplete.preflight_indexes(settings, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("incomplete indexed NCSP sections"),
            "{error:#}"
        );
        let mut different_header = open();
        different_header.counts[Section::Chain.index()] += 1;
        let error = different_header
            .preflight_indexes(settings, None)
            .unwrap_err();
        assert!(error.to_string().contains("header changed"), "{error:#}");
        for system in [source, unused] {
            system.shutdown().await.unwrap();
        }
    }
}
