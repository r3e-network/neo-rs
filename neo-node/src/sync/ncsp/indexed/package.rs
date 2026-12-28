//! Shared signed-package reader for import and offline inspection.
//! Compare the bytes consumed by the decoder with the signed file digest
//! again before publishing any output or clearing the import sentinel.

mod receiver;

use super::commitment::Contents;
use super::format::{FrameState, Manifest, Rows, STORE_COUNT, Section};
use super::records::Audit;
use super::*;
use crate::sync::ncsp::{detached_signature, v3::frame_reader::for_each_frame};
use neo_cryptography::{Hex, pqc::ML_DSA_65_PUBLIC_KEY_LEN};
use sha2::{Digest, Sha256};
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

    pub(super) fn scan(
        &mut self,
        mut audit: Audit,
        mut apply: impl FnMut(Section, Rows) -> Result<()>,
    ) -> Result<Audit> {
        let mut frames = FrameState::new(self.counts);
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
    let (mut audit, receiver) = receiver::check(target, &package)?;
    if state_input.is_some() {
        audit.digests.capture_state();
    } else if let Some(path) = state_stream {
        audit.digests.stream_state(path)?;
    }
    let audit = package.scan(audit, |_, _| Ok(()))?;
    let mut history = package.manifest.history.clone();
    let contents = audit
        .finish(&mut history, None)?
        .finish(&package.manifest, package.counts)?;
    if let Some(expected) = pins.expect_id.as_deref() {
        ensure!(
            contents.snapshot_id.eq_ignore_ascii_case(expected),
            "indexed NCSP snapshot ID mismatch"
        );
    }
    let mut checks = serde_json::json!({
        "operator_signature":"ML-DSA-65",
        "records_checked":true,
        "ledger_checked":false,
        "archive_links_checked":false,
        "state_root_verified":false,
        "execution_replayed":false,
        "proof_verified":false
    });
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
    Ok(result)
}
