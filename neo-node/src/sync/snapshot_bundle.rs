//! Offline/NeoFS zero-trust snapshot bundle packager and verifier.
//!
//! Exports a trusted archive MPT into a portable directory containing
//! `manifest.json` ([`StateSnapshotManifest`]) plus sequential checksummed
//! `chunk_NNNNNN.bin` ([`SidecarResponse::StateRange`]) frames, and imports
//! bundles into a fresh store with full SHA-256 and Merkle range-proof
//! verification (zero trust in the hosting filesystem, HTTP mirror, or NeoFS
//! storage node).

use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};
use anyhow::{Context, Result, bail};
use neo_primitives::UInt256;
use neo_primitives::durable_fs::write_file_durable;
use neo_storage::persistence::{Store, StoreCache};
use neo_system::state_service::sidecar::{SidecarResponse, encode_sidecar_response};
use neo_system::state_service::snap_sync::{build_state_range_proof, next_storage_key};
use neo_system::state_service::snapshot_manifest::{
    SNAPSHOT_MANIFEST_VERSION, StateSnapshotManifest, verify_and_apply_manifest_chunk,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// File name of the canonical snapshot manifest inside a bundle directory.
pub(crate) const MANIFEST_FILE_NAME: &str = "manifest.json";

/// Hard upper bound on `manifest.json` size to avoid unbounded memory reads.
const MAX_MANIFEST_JSON_BYTES: u64 = 16 * 1024 * 1024;

/// Summary returned by [`import_snapshot_bundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotImportStats {
    /// Total verified key/value entries committed.
    pub(crate) entries_applied: u64,
    /// Number of verified chunks applied.
    pub(crate) chunks_applied: usize,
    /// Canonical SHA-256 digest of the imported manifest.
    pub(crate) manifest_digest: UInt256,
}

fn chunk_path(dir: &Path, chunk_index: u32) -> PathBuf {
    dir.join(format!("chunk_{chunk_index:06}.bin"))
}

/// Exports the archive MPT rooted at `(root_index, root_hash)` into `out_dir`.
///
/// Refuses to overwrite a directory that already contains `manifest.json`.
pub(crate) fn export_snapshot_bundle(
    store: &Arc<dyn Store>,
    out_dir: &Path,
    network_magic: u32,
    root_index: u32,
    root_hash: UInt256,
    chunk_size: u32,
) -> Result<(StateSnapshotManifest, UInt256)> {
    if chunk_size == 0 {
        bail!("snapshot-export --chunk-size must be >= 1");
    }
    let manifest_path = out_dir.join(MANIFEST_FILE_NAME);
    if manifest_path.exists() {
        bail!(
            "refusing to overwrite existing snapshot manifest at '{}'",
            manifest_path.display()
        );
    }
    std::fs::create_dir_all(out_dir).with_context(|| {
        format!(
            "failed to create snapshot output dir '{}'",
            out_dir.display()
        )
    })?;

    let cache = StoreCache::new(Arc::clone(store));
    let mut cursor = Vec::new();
    let mut chunks = Vec::new();
    let mut total_entries: u64 = 0;

    loop {
        let proof = build_state_range_proof(&cache, root_hash, &cursor, chunk_size as usize)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .with_context(|| format!("failed to build state range proof at root {root_hash}"))?;
        let next_cursor = if proof.is_complete_tail {
            None
        } else {
            let last = proof
                .entries
                .last()
                .context("non-tail state range proof returned zero entries")?;
            next_storage_key(&last.0)
        };
        let chunk_idx = u32::try_from(chunks.len()).context("snapshot chunk count overflow")?;
        let frame = encode_sidecar_response(&SidecarResponse::from_proof(root_hash, proof))
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let (_root, chunk_ref) = StateSnapshotManifest::chunk_ref_from_frame(chunk_idx, &frame)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let dest = chunk_path(out_dir, chunk_idx);
        write_file_durable(&dest, &frame)
            .with_context(|| format!("failed to write snapshot chunk '{}'", dest.display()))?;
        total_entries = total_entries
            .checked_add(u64::from(chunk_ref.entry_count))
            .context("snapshot total_entries overflow")?;
        chunks.push(chunk_ref);
        match next_cursor {
            Some(next) => cursor = next,
            None => break,
        }
    }

    let manifest = StateSnapshotManifest {
        version: SNAPSHOT_MANIFEST_VERSION,
        network_magic,
        root_index,
        root_hash,
        total_entries,
        chunks,
    };
    manifest
        .validate(network_magic, root_index, root_hash)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let digest = manifest.digest();
    let json = serde_json::to_vec_pretty(&manifest).context("failed to serialize manifest.json")?;
    write_file_durable(&manifest_path, &json)
        .with_context(|| format!("failed to write '{}'", manifest_path.display()))?;
    Ok((manifest, digest))
}

/// Validates `manifest.json` in `in_dir` against `(expected_network, trusted_root_index,
/// trusted_root_hash)` and imports every cryptographically verified chunk into `store`.
pub(crate) fn import_snapshot_bundle(
    store: &Arc<dyn Store>,
    in_dir: &Path,
    expected_network: u32,
    trusted_root_index: u32,
    trusted_root_hash: UInt256,
    progress: &SyncProgress,
) -> Result<SnapshotImportStats> {
    progress.begin(SyncKind::StateBundle, Phase::Resolving);
    progress.target_height(trusted_root_index);
    let manifest_path = in_dir.join(MANIFEST_FILE_NAME);
    let meta = std::fs::metadata(&manifest_path)
        .with_context(|| format!("failed to stat '{}'", manifest_path.display()))?;
    if meta.len() > MAX_MANIFEST_JSON_BYTES {
        bail!(
            "snapshot manifest '{}' exceeds {MAX_MANIFEST_JSON_BYTES} bytes",
            manifest_path.display()
        );
    }
    let raw = std::fs::read(&manifest_path)
        .with_context(|| format!("failed to read '{}'", manifest_path.display()))?;
    let manifest: StateSnapshotManifest = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse '{}'", manifest_path.display()))?;
    manifest
        .validate(expected_network, trusted_root_index, trusted_root_hash)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let mut entries_applied: u64 = 0;
    let total_chunks = manifest.chunks.len();
    let total = Some(manifest.total_entries);
    progress.update(Phase::RestoringState, Unit::Rows, 0, total);
    for (i, chunk) in manifest.chunks.iter().enumerate() {
        let path = chunk_path(in_dir, chunk.chunk_index);
        let chunk_meta = std::fs::metadata(&path)
            .with_context(|| format!("failed to stat snapshot chunk '{}'", path.display()))?;
        if chunk_meta.len() != u64::from(chunk.byte_len) {
            bail!(
                "snapshot chunk '{}' size mismatch: expected {} bytes, found {} bytes",
                path.display(),
                chunk.byte_len,
                chunk_meta.len()
            );
        }
        let frame_bytes = std::fs::read(&path)
            .with_context(|| format!("failed to read snapshot chunk '{}'", path.display()))?;
        let next =
            verify_and_apply_manifest_chunk(store, &manifest, chunk.chunk_index, &frame_bytes)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| {
                    format!("snapshot chunk {} failed verification", chunk.chunk_index)
                })?;
        entries_applied += u64::from(chunk.entry_count);
        let is_last = i + 1 == total_chunks;
        if is_last != next.is_none() {
            bail!(
                "snapshot chunk {} tail state disagrees with manifest (is_last={is_last})",
                chunk.chunk_index
            );
        }
        progress.update(Phase::RestoringState, Unit::Rows, entries_applied, total);
    }

    Ok(SnapshotImportStats {
        entries_applied,
        chunks_applied: total_chunks,
        manifest_digest: manifest.digest(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::persistence::providers::MemoryStore;
    use neo_storage::types::{StorageItem, StorageKey};
    use neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state;

    #[test]
    fn snapshot_bundle_export_import_roundtrips_and_rejects_tamper() {
        const MAGIC: u32 = 860_833_102;
        let src: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut sc = StoreCache::new_from_snapshot(src.snapshot());
        for i in 0..75u32 {
            let mut key = vec![20u8];
            key.extend_from_slice(&i.to_be_bytes());
            sc.try_add(
                StorageKey::new(7, key),
                StorageItem::from_bytes(format!("entry-{i}").into_bytes()),
            )
            .expect("add");
        }
        sc.try_commit().expect("commit");
        let (root, _) = rebuild_mpt_from_plain_state(&src, 15, true).expect("rebuild archive");

        let dir = tempfile::tempdir().expect("tempdir");
        let (manifest, digest) =
            export_snapshot_bundle(&src, dir.path(), MAGIC, 15, root.root_hash, 32)
                .expect("export");
        assert_eq!(manifest.chunks.len(), 3);
        assert_eq!(manifest.total_entries, 75);

        // Overwrite refusal.
        assert!(export_snapshot_bundle(&src, dir.path(), MAGIC, 15, root.root_hash, 32).is_err());

        // Verified import into empty store matches exact StateRoot.
        let dst: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let progress = SyncProgress::recording();
        let stats = import_snapshot_bundle(&dst, dir.path(), MAGIC, 15, root.root_hash, &progress)
            .expect("import");
        assert_eq!(stats.entries_applied, 75);
        assert_eq!(stats.chunks_applied, 3);
        assert_eq!(stats.manifest_digest, digest);
        let rows: Vec<_> = progress
            .events()
            .into_iter()
            .filter(|event| event.unit == Some(Unit::Rows))
            .map(|event| {
                assert_eq!(event.kind, SyncKind::StateBundle);
                assert_eq!(event.phase, Phase::RestoringState);
                assert_eq!(event.target_height, Some(15));
                assert_eq!(event.total, Some(75));
                event.done
            })
            .collect();
        assert_eq!(rows, [0, 32, 64, 75]);
        let (rebuilt, _) = rebuild_mpt_from_plain_state(&dst, 15, false).expect("dst rebuild");
        assert_eq!(rebuilt.root_hash, root.root_hash);

        // Tampering any chunk byte fails import cleanly.
        let chunk0 = chunk_path(dir.path(), 0);
        let mut bytes = std::fs::read(&chunk0).expect("read chunk0");
        bytes[18] ^= 0x80;
        std::fs::write(&chunk0, bytes).expect("corrupt chunk0");
        let dst2: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let failed = SyncProgress::recording();
        let attempt = failed.attempt();
        assert!(
            import_snapshot_bundle(&dst2, dir.path(), MAGIC, 15, root.root_hash, &failed).is_err()
        );
        drop(attempt);
        let last = failed.snapshot().unwrap();
        assert_eq!((last.phase, last.done), (Phase::RestoringState, 0));
        assert_eq!(serde_json::to_value(last).unwrap()["state"], "failed");
    }
}
