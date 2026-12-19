//! Canonical state-snapshot manifest and verified range-chunk importer.
//!
//! Enables zero-trust distribution of authenticated Neo N3 state snapshots over
//! NeoFS containers or plain HTTP/object-store mirrors with **zero** changes to
//! the 23 canonical P2P commands.
//!
//! A producer splits a trusted archive MPT at `root_index` into contiguous
//! [`SidecarResponse::StateRange`] binary frames, records their lengths, key
//! boundaries, entry counts, and SHA-256 digests in a [`StateSnapshotManifest`],
//! and publishes the chunks + manifest. A joining node validates the manifest
//! against a committee-signed `(root_index, root_hash)` and applies each chunk
//! through [`verify_and_apply_manifest_chunk`], which checks the digest, decodes
//! the frame, verifies the canonical Merkle range proof, and commits the proven
//! plain-state slice.

use crate::state_service::sidecar::{MAX_SIDECAR_FRAME_BYTES, decode_sidecar_response};
use crate::state_service::snap_sync::{
    MAX_RANGE_PROOF_ENTRIES, next_storage_key, verify_and_apply_snap_range,
};
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use neo_storage::persistence::Store;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;

/// Current binary/JSON schema version for [`StateSnapshotManifest`].
pub const SNAPSHOT_MANIFEST_VERSION: u8 = 1;

/// Maximum chunk entries permitted inside a single [`StateSnapshotManifest`].
pub const MAX_SNAPSHOT_MANIFEST_CHUNKS: usize = 65_536;

/// Maximum byte size accepted for a single serialized snapshot chunk frame.
pub const MAX_SNAPSHOT_CHUNK_BYTES: usize = MAX_SIDECAR_FRAME_BYTES;

/// Metadata describing one serialized [`SidecarResponse::StateRange`] chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSnapshotChunkRef {
    /// Zero-based sequential chunk index.
    pub chunk_index: u32,
    /// Inclusive starting storage key (`empty` for chunk 0).
    pub origin: Vec<u8>,
    /// Last storage key in this chunk (`None` only when `entry_count == 0`).
    pub last_key: Option<Vec<u8>>,
    /// Exact number of key/value entries carried in this chunk.
    pub entry_count: u32,
    /// Exact byte length of the serialized sidecar frame.
    pub byte_len: u32,
    /// SHA-256 digest of the serialized sidecar frame bytes.
    pub sha256: [u8; 32],
    /// `true` iff this chunk terminates the trie keyspace with no omitted tail keys.
    pub is_complete_tail: bool,
}

/// Complete manifest describing an immutable snapshot anchored at a trusted `StateRoot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSnapshotManifest {
    /// Schema version (must equal [`SNAPSHOT_MANIFEST_VERSION`]).
    pub version: u8,
    /// Neo N3 network magic number.
    pub network_magic: u32,
    /// Ledger block height of the snapshot's `StateRoot`.
    pub root_index: u32,
    /// Trusted committee-signed state root hash at `root_index`.
    pub root_hash: UInt256,
    /// Sum of `entry_count` across all chunks.
    pub total_entries: u64,
    /// Contiguous, non-overlapping chunk descriptors covering the entire trie.
    pub chunks: Vec<StateSnapshotChunkRef>,
}

/// Validation or import error for a [`StateSnapshotManifest`] or chunk frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotManifestError {
    /// Unsupported manifest schema version.
    UnsupportedVersion(u8),
    /// Network magic does not match the local chain.
    NetworkMismatch {
        /// Expected local network magic.
        expected: u32,
        /// Network magic declared in the manifest.
        actual: u32,
    },
    /// Root height or hash does not match the trusted `StateRoot`.
    RootMismatch {
        /// Expected trusted state-root block index.
        expected_index: u32,
        /// Block index declared in the manifest.
        actual_index: u32,
        /// Expected trusted state-root hash.
        expected_hash: UInt256,
        /// State-root hash declared in the manifest.
        actual_hash: UInt256,
    },
    /// Structural invariant violated (gap, overlap, bad count, missing tail, etc.).
    InvalidStructure(String),
    /// Requested chunk index is not present in the manifest.
    ChunkOutOfRange(u32),
    /// Serialized chunk frame size does not match manifest metadata or exceeds cap.
    SizeMismatch {
        /// Expected serialized frame byte length.
        expected: usize,
        /// Actual serialized frame byte length.
        actual: usize,
    },
    /// Serialized chunk frame SHA-256 digest does not match manifest metadata.
    DigestMismatch,
    /// Sidecar frame decoding failed or returned `UnsupportedRoot`.
    FrameCodec(String),
    /// Decoded chunk fields disagree with the manifest entry or failed Merkle verification.
    Verification(String),
}

impl fmt::Display for SnapshotManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported snapshot manifest version {v}")
            }
            Self::NetworkMismatch { expected, actual } => {
                write!(
                    f,
                    "snapshot manifest network magic mismatch: expected {expected}, got {actual}"
                )
            }
            Self::RootMismatch {
                expected_index,
                actual_index,
                expected_hash,
                actual_hash,
            } => write!(
                f,
                "snapshot manifest root mismatch: expected ({expected_index}, {expected_hash}), got ({actual_index}, {actual_hash})"
            ),
            Self::InvalidStructure(msg) => write!(f, "invalid snapshot manifest: {msg}"),
            Self::ChunkOutOfRange(idx) => {
                write!(f, "snapshot chunk index {idx} out of range")
            }
            Self::SizeMismatch { expected, actual } => {
                write!(
                    f,
                    "snapshot chunk byte length mismatch: expected {expected}, got {actual}"
                )
            }
            Self::DigestMismatch => write!(f, "snapshot chunk sha256 digest mismatch"),
            Self::FrameCodec(msg) => write!(f, "snapshot chunk codec error: {msg}"),
            Self::Verification(msg) => write!(f, "snapshot chunk verification failed: {msg}"),
        }
    }
}

impl std::error::Error for SnapshotManifestError {}

impl StateSnapshotManifest {
    /// Builds a [`StateSnapshotChunkRef`] from a serialized [`SidecarResponse::StateRange`] frame.
    pub fn chunk_ref_from_frame(
        chunk_index: u32,
        frame_bytes: &[u8],
    ) -> Result<(UInt256, StateSnapshotChunkRef), SnapshotManifestError> {
        if frame_bytes.len() > MAX_SNAPSHOT_CHUNK_BYTES {
            return Err(SnapshotManifestError::SizeMismatch {
                expected: MAX_SNAPSHOT_CHUNK_BYTES,
                actual: frame_bytes.len(),
            });
        }
        let resp = decode_sidecar_response(frame_bytes)
            .map_err(|e| SnapshotManifestError::FrameCodec(e.to_string()))?;
        let (root_hash, proof) = resp
            .into_proof()
            .ok_or_else(|| SnapshotManifestError::FrameCodec("chunk is UnsupportedRoot".into()))?;
        let entry_count = u32::try_from(proof.entries.len()).map_err(|_| {
            SnapshotManifestError::InvalidStructure("chunk entry count exceeds u32".into())
        })?;
        let byte_len = u32::try_from(frame_bytes.len()).map_err(|_| {
            SnapshotManifestError::InvalidStructure("chunk byte length exceeds u32".into())
        })?;
        let last_key = proof.entries.last().map(|(k, _)| k.clone());
        let sha256 = Crypto::sha256(frame_bytes);
        Ok((
            root_hash,
            StateSnapshotChunkRef {
                chunk_index,
                origin: proof.origin,
                last_key,
                entry_count,
                byte_len,
                sha256,
                is_complete_tail: proof.is_complete_tail,
            },
        ))
    }

    /// Computes a deterministic SHA-256 digest over the canonical binary layout
    /// of this manifest (independent of JSON whitespace or key order).
    #[must_use]
    pub fn digest(&self) -> UInt256 {
        let mut buf = Vec::with_capacity(64 + self.chunks.len() * 64);
        buf.push(self.version);
        buf.extend_from_slice(&self.network_magic.to_le_bytes());
        buf.extend_from_slice(&self.root_index.to_le_bytes());
        buf.extend_from_slice(self.root_hash.as_ref());
        buf.extend_from_slice(&self.total_entries.to_le_bytes());
        buf.extend_from_slice(&(self.chunks.len() as u64).to_le_bytes());
        for chunk in &self.chunks {
            buf.extend_from_slice(&chunk.chunk_index.to_le_bytes());
            buf.extend_from_slice(&(chunk.origin.len() as u32).to_le_bytes());
            buf.extend_from_slice(&chunk.origin);
            match &chunk.last_key {
                Some(key) => {
                    buf.push(1);
                    buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
                    buf.extend_from_slice(key);
                }
                None => buf.push(0),
            }
            buf.extend_from_slice(&chunk.entry_count.to_le_bytes());
            buf.extend_from_slice(&chunk.byte_len.to_le_bytes());
            buf.extend_from_slice(&chunk.sha256);
            buf.push(u8::from(chunk.is_complete_tail));
        }
        let hash = Crypto::sha256(&buf);
        UInt256::from_bytes(&hash).expect("sha256 produces 32 bytes")
    }

    /// Validates all structural, range-continuity, and trust-anchor invariants.
    pub fn validate(
        &self,
        expected_network: u32,
        trusted_root_index: u32,
        trusted_root_hash: UInt256,
    ) -> Result<(), SnapshotManifestError> {
        if self.version != SNAPSHOT_MANIFEST_VERSION {
            return Err(SnapshotManifestError::UnsupportedVersion(self.version));
        }
        if self.network_magic != expected_network {
            return Err(SnapshotManifestError::NetworkMismatch {
                expected: expected_network,
                actual: self.network_magic,
            });
        }
        if self.root_index != trusted_root_index || self.root_hash != trusted_root_hash {
            return Err(SnapshotManifestError::RootMismatch {
                expected_index: trusted_root_index,
                actual_index: self.root_index,
                expected_hash: trusted_root_hash,
                actual_hash: self.root_hash,
            });
        }
        if self.chunks.is_empty() {
            return Err(SnapshotManifestError::InvalidStructure(
                "manifest must contain at least one chunk".into(),
            ));
        }
        if self.chunks.len() > MAX_SNAPSHOT_MANIFEST_CHUNKS {
            return Err(SnapshotManifestError::InvalidStructure(format!(
                "manifest chunk count exceeds {MAX_SNAPSHOT_MANIFEST_CHUNKS}"
            )));
        }

        let mut expected_origin = Vec::new();
        let mut entry_sum: u64 = 0;
        let last_idx = self.chunks.len() - 1;

        for (pos, chunk) in self.chunks.iter().enumerate() {
            if chunk.chunk_index as usize != pos {
                return Err(SnapshotManifestError::InvalidStructure(format!(
                    "expected chunk_index {pos}, got {}",
                    chunk.chunk_index
                )));
            }
            if chunk.origin != expected_origin {
                return Err(SnapshotManifestError::InvalidStructure(format!(
                    "chunk {pos} origin breaks contiguous cursor sequence"
                )));
            }
            if (chunk.byte_len as usize) > MAX_SNAPSHOT_CHUNK_BYTES {
                return Err(SnapshotManifestError::InvalidStructure(format!(
                    "chunk {pos} byte_len exceeds {MAX_SNAPSHOT_CHUNK_BYTES}"
                )));
            }
            if (chunk.entry_count as usize) > MAX_RANGE_PROOF_ENTRIES {
                return Err(SnapshotManifestError::InvalidStructure(format!(
                    "chunk {pos} entry_count exceeds {MAX_RANGE_PROOF_ENTRIES}"
                )));
            }
            let is_last = pos == last_idx;
            if chunk.is_complete_tail != is_last {
                return Err(SnapshotManifestError::InvalidStructure(format!(
                    "chunk {pos} has is_complete_tail={}, expected {is_last}",
                    chunk.is_complete_tail
                )));
            }
            match (&chunk.last_key, chunk.entry_count) {
                (None, 0) => {
                    if !is_last || self.chunks.len() != 1 {
                        return Err(SnapshotManifestError::InvalidStructure(format!(
                            "chunk {pos} is empty but manifest has multiple chunks"
                        )));
                    }
                }
                (Some(last_key), count) if count > 0 => {
                    if chunk.origin.as_slice() > last_key.as_slice() {
                        return Err(SnapshotManifestError::InvalidStructure(format!(
                            "chunk {pos} origin exceeds last_key"
                        )));
                    }
                    if !is_last {
                        expected_origin = next_storage_key(last_key).ok_or_else(|| {
                            SnapshotManifestError::InvalidStructure(format!(
                                "chunk {pos} ends at maximum storage key before tail"
                            ))
                        })?;
                    }
                }
                _ => {
                    return Err(SnapshotManifestError::InvalidStructure(format!(
                        "chunk {pos} last_key presence disagrees with entry_count {}",
                        chunk.entry_count
                    )));
                }
            }
            entry_sum = entry_sum
                .checked_add(u64::from(chunk.entry_count))
                .ok_or_else(|| {
                    SnapshotManifestError::InvalidStructure("total_entries overflow".into())
                })?;
        }

        if entry_sum != self.total_entries {
            return Err(SnapshotManifestError::InvalidStructure(format!(
                "total_entries mismatch: header={}, sum={entry_sum}",
                self.total_entries
            )));
        }

        Ok(())
    }
}

/// Verifies one downloaded snapshot chunk against `manifest` and commits its
/// cryptographically proven plain-state slice into `store`.
///
/// Returns the next inclusive cursor returned by [`verify_and_apply_snap_range`].
pub fn verify_and_apply_manifest_chunk(
    store: &Arc<dyn Store>,
    manifest: &StateSnapshotManifest,
    chunk_index: u32,
    frame_bytes: &[u8],
) -> Result<Option<Vec<u8>>, SnapshotManifestError> {
    let chunk = manifest
        .chunks
        .get(chunk_index as usize)
        .filter(|c| c.chunk_index == chunk_index)
        .ok_or(SnapshotManifestError::ChunkOutOfRange(chunk_index))?;

    let expected_len = chunk.byte_len as usize;
    if expected_len > MAX_SNAPSHOT_CHUNK_BYTES || frame_bytes.len() != expected_len {
        return Err(SnapshotManifestError::SizeMismatch {
            expected: expected_len,
            actual: frame_bytes.len(),
        });
    }
    if Crypto::sha256(frame_bytes) != chunk.sha256 {
        return Err(SnapshotManifestError::DigestMismatch);
    }

    let resp = decode_sidecar_response(frame_bytes)
        .map_err(|e| SnapshotManifestError::FrameCodec(e.to_string()))?;
    let (frame_root, proof) = resp
        .into_proof()
        .ok_or_else(|| SnapshotManifestError::FrameCodec("chunk is UnsupportedRoot".into()))?;

    if frame_root != manifest.root_hash {
        return Err(SnapshotManifestError::Verification(format!(
            "chunk root {} does not match manifest root {}",
            frame_root, manifest.root_hash
        )));
    }
    if proof.origin != chunk.origin {
        return Err(SnapshotManifestError::Verification(
            "chunk origin does not match manifest".into(),
        ));
    }
    if proof.entries.len() != chunk.entry_count as usize {
        return Err(SnapshotManifestError::Verification(format!(
            "chunk entry count mismatch: expected {}, got {}",
            chunk.entry_count,
            proof.entries.len()
        )));
    }
    if proof.entries.last().map(|(k, _)| k.as_slice()) != chunk.last_key.as_deref() {
        return Err(SnapshotManifestError::Verification(
            "chunk last_key does not match manifest".into(),
        ));
    }
    if proof.is_complete_tail != chunk.is_complete_tail {
        return Err(SnapshotManifestError::Verification(
            "chunk is_complete_tail flag does not match manifest".into(),
        ));
    }

    verify_and_apply_snap_range(store, manifest.root_hash, &chunk.origin, &proof)
        .map_err(|e| SnapshotManifestError::Verification(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_service::sidecar::{SidecarResponse, encode_sidecar_response};
    use crate::state_service::snap_sync::{build_state_range_proof, rebuild_mpt_from_plain_state};
    use neo_storage::persistence::providers::MemoryStore;
    use neo_storage::persistence::{SeekDirection, StoreCache};
    use neo_storage::types::{StorageItem, StorageKey};

    fn seed_archive(count: usize) -> (Arc<dyn Store>, UInt256) {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut sc = StoreCache::new_from_snapshot(store.snapshot());
        for i in 0..count {
            let mut key = vec![20u8];
            key.extend_from_slice(&(i as u32).to_be_bytes());
            sc.try_add(
                StorageKey::new(7, key),
                StorageItem::from_bytes(format!("val-{i}").into_bytes()),
            )
            .expect("add");
        }
        sc.try_commit().expect("commit");
        let (root, _) = rebuild_mpt_from_plain_state(&store, 12, true).expect("rebuild");
        (store, root.root_hash)
    }

    #[test]
    fn manifest_validates_applies_all_chunks_and_rejects_tamper_or_gaps() {
        const MAGIC: u32 = 860_833_102;
        let (src, root_hash) = seed_archive(85);
        let src_cache = StoreCache::new(Arc::clone(&src));

        let mut cursor = Vec::new();
        let mut frames = Vec::new();
        let mut chunks = Vec::new();
        let mut total_entries = 0u64;
        loop {
            let proof = build_state_range_proof(&src_cache, root_hash, &cursor, 30).expect("proof");
            let next = if proof.is_complete_tail {
                None
            } else {
                next_storage_key(&proof.entries.last().expect("non-empty").0)
            };
            let frame = encode_sidecar_response(&SidecarResponse::from_proof(root_hash, proof))
                .expect("enc");
            let (frame_root, chunk_ref) =
                StateSnapshotManifest::chunk_ref_from_frame(chunks.len() as u32, &frame)
                    .expect("chunk ref");
            assert_eq!(frame_root, root_hash);
            total_entries += u64::from(chunk_ref.entry_count);
            chunks.push(chunk_ref);
            frames.push(frame);
            match next {
                Some(k) => cursor = k,
                None => break,
            }
        }
        assert_eq!(chunks.len(), 3);

        let manifest = StateSnapshotManifest {
            version: SNAPSHOT_MANIFEST_VERSION,
            network_magic: MAGIC,
            root_index: 12,
            root_hash,
            total_entries,
            chunks,
        };
        manifest
            .validate(MAGIC, 12, root_hash)
            .expect("valid manifest");
        let digest_a = manifest.digest();
        let digest_b = manifest.clone().digest();
        assert_eq!(digest_a, digest_b);
        let mut flipped = manifest.clone();
        flipped.total_entries += 1;
        assert_ne!(digest_a, flipped.digest());

        // Apply every chunk into a brand-new empty store and verify identical tip MPT root.
        let dst: Arc<dyn Store> = Arc::new(MemoryStore::new());
        for (i, frame) in frames.iter().enumerate() {
            let next = verify_and_apply_manifest_chunk(&dst, &manifest, i as u32, frame)
                .expect("apply chunk");
            assert_eq!(next.is_none(), i + 1 == frames.len());
        }
        let dst_count = dst.find(None, SeekDirection::Forward).count();
        assert_eq!(dst_count, 85);
        let (rebuilt, _) = rebuild_mpt_from_plain_state(&dst, 12, false).expect("dst rebuild");
        assert_eq!(rebuilt.root_hash, root_hash);

        // Tampered frame byte must fail digest check.
        let mut tampered = frames[0].clone();
        tampered[20] ^= 0x01;
        assert_eq!(
            verify_and_apply_manifest_chunk(&dst, &manifest, 0, &tampered),
            Err(SnapshotManifestError::DigestMismatch)
        );

        // Cursor gap between chunk 0 and chunk 1 must fail manifest validation.
        let mut gapped = manifest.clone();
        gapped.chunks[1].origin.push(0x99);
        assert!(matches!(
            gapped.validate(MAGIC, 12, root_hash),
            Err(SnapshotManifestError::InvalidStructure(_))
        ));

        // Network magic or root mismatch must fail closed.
        assert!(matches!(
            manifest.validate(MAGIC + 1, 12, root_hash),
            Err(SnapshotManifestError::NetworkMismatch { .. })
        ));
        assert!(matches!(
            manifest.validate(MAGIC, 13, root_hash),
            Err(SnapshotManifestError::RootMismatch { .. })
        ));
    }
}
