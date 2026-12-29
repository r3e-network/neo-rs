//! `Extension0` (`0xF0`) State-Sync Sidecar binary protocol frame codec.
//!
//! Enables `neo-rs` peers that advertise `NodeCapabilityType::Extension0` to
//! exchange authenticated [`StateRangeProof`] chunks for Snap Sync without
//! modifying any of the 23 canonical Neo N3 P2P message commands.
//! Peers lacking `Extension0` (such as official C# `v3.11.3` nodes) fall back
//! cleanly to NeoFS snapshots or `.acc` + Staged Sync.

use crate::state_service::snap_sync::{
    MAX_RANGE_PROOF_ENTRIES, MAX_RANGE_PROOF_NODES, StateRangeProof,
};
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader};
use std::fmt;

/// Sidecar wire protocol version negotiated over `Extension0` capability endpoints.
pub const SIDECAR_PROTOCOL_VERSION: u8 = 1;

/// Hard upper bound on a single encoded sidecar frame payload (16 MiB).
pub const MAX_SIDECAR_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// 4-byte magic tag identifying `neo-rs` state-sync sidecar frames.
pub const SIDECAR_MAGIC: [u8; 4] = *b"NSNS";

const TAG_GET_STATE_RANGE: u8 = 1;
const TAG_STATE_RANGE: u8 = 2;
const TAG_UNSUPPORTED_ROOT: u8 = 3;
const HEADER_BYTES: usize = 4 + 1 + 4 + 4;

/// Request message sent by a syncing node to a sidecar-capable peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarRequest {
    /// Requests a contiguous proven range starting at `origin` under `root_hash`.
    GetStateRange {
        /// Trusted committee-signed state root hash.
        root_hash: UInt256,
        /// Inclusive lower-bound storage key (`empty` = start of trie).
        origin: Vec<u8>,
        /// Maximum entries requested in this chunk.
        max_entries: u32,
    },
}

/// Response message returned by a sidecar-capable peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarResponse {
    /// Contiguous range proof anchored to the requested `root_hash`.
    StateRange {
        /// Requested state root hash echoed for frame correlation.
        root_hash: UInt256,
        /// Inclusive lower bound storage key.
        origin: Vec<u8>,
        /// Strictly ascending `(raw_key, value)` pairs.
        entries: Vec<(Vec<u8>, Vec<u8>)>,
        /// Canonical boundary MPT nodes without reference counts.
        proof_nodes: Vec<Vec<u8>>,
        /// `true` iff no entry exists strictly past the last returned key.
        is_complete_tail: bool,
    },
    /// Peer does not hold an archive trie for the requested root.
    UnsupportedRoot {
        /// Requested root hash that could not be served.
        root_hash: UInt256,
    },
}

impl SidecarResponse {
    /// Wraps a [`StateRangeProof`] into a wire response.
    #[must_use]
    pub fn from_proof(root_hash: UInt256, proof: StateRangeProof) -> Self {
        Self::StateRange {
            root_hash,
            origin: proof.origin,
            entries: proof.entries,
            proof_nodes: proof.proof_nodes,
            is_complete_tail: proof.is_complete_tail,
        }
    }

    /// Extracts the inner [`StateRangeProof`] when present.
    #[must_use]
    pub fn into_proof(self) -> Option<(UInt256, StateRangeProof)> {
        match self {
            Self::StateRange {
                root_hash,
                origin,
                entries,
                proof_nodes,
                is_complete_tail,
            } => Some((
                root_hash,
                StateRangeProof {
                    origin,
                    entries,
                    proof_nodes,
                    is_complete_tail,
                },
            )),
            Self::UnsupportedRoot { .. } => None,
        }
    }
}

/// Decode/validation errors for `Extension0` sidecar frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarCodecError {
    /// Frame shorter than header or payload length mismatch.
    Truncated,
    /// Leading magic bytes do not match [`SIDECAR_MAGIC`].
    BadMagic,
    /// Protocol version does not match [`SIDECAR_PROTOCOL_VERSION`].
    UnsupportedVersion(u8),
    /// Declared or actual frame exceeds [`MAX_SIDECAR_FRAME_BYTES`].
    Oversized,
    /// Frame payload failed the 4-byte SHA-256 integrity tag check.
    BadChecksum,
    /// Payload binary structure is invalid or exceeds DoS caps.
    Payload(String),
}

impl fmt::Display for SidecarCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "sidecar frame truncated"),
            Self::BadMagic => write!(f, "invalid sidecar frame magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported sidecar protocol version {v}"),
            Self::Oversized => {
                write!(f, "sidecar frame exceeds {MAX_SIDECAR_FRAME_BYTES} bytes")
            }
            Self::BadChecksum => write!(f, "sidecar frame checksum mismatch"),
            Self::Payload(msg) => write!(f, "sidecar payload codec error: {msg}"),
        }
    }
}

impl std::error::Error for SidecarCodecError {}

fn wrap_frame(payload: &[u8]) -> Result<Vec<u8>, SidecarCodecError> {
    if payload.len() > MAX_SIDECAR_FRAME_BYTES {
        return Err(SidecarCodecError::Oversized);
    }
    let tag = Crypto::sha256(payload);
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(&SIDECAR_MAGIC);
    frame.push(SIDECAR_PROTOCOL_VERSION);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&tag[..4]);
    frame.extend_from_slice(payload);
    Ok(frame)
}

fn unwrap_frame(frame: &[u8]) -> Result<&[u8], SidecarCodecError> {
    if frame.len() < HEADER_BYTES {
        return Err(SidecarCodecError::Truncated);
    }
    if frame[0..4] != SIDECAR_MAGIC {
        return Err(SidecarCodecError::BadMagic);
    }
    if frame[4] != SIDECAR_PROTOCOL_VERSION {
        return Err(SidecarCodecError::UnsupportedVersion(frame[4]));
    }
    let payload_len = u32::from_le_bytes([frame[5], frame[6], frame[7], frame[8]]) as usize;
    if payload_len > MAX_SIDECAR_FRAME_BYTES {
        return Err(SidecarCodecError::Oversized);
    }
    if frame.len() != HEADER_BYTES + payload_len {
        return Err(SidecarCodecError::Truncated);
    }
    let payload = &frame[HEADER_BYTES..];
    let actual_tag = Crypto::sha256(payload);
    if actual_tag[..4] != frame[9..13] {
        return Err(SidecarCodecError::BadChecksum);
    }
    Ok(payload)
}

fn read_bytes(reader: &mut MemoryReader<'_>) -> Result<Vec<u8>, SidecarCodecError> {
    let len = reader
        .read_uint32()
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))? as usize;
    if len > MAX_SIDECAR_FRAME_BYTES {
        return Err(SidecarCodecError::Oversized);
    }
    reader
        .read_bytes(len)
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))
}

fn write_bytes(writer: &mut BinaryWriter, bytes: &[u8]) -> Result<(), SidecarCodecError> {
    let len = u32::try_from(bytes.len()).map_err(|_| SidecarCodecError::Oversized)?;
    writer
        .write_u32(len)
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
    writer
        .write_bytes(bytes)
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))
}

fn read_hash(reader: &mut MemoryReader<'_>) -> Result<UInt256, SidecarCodecError> {
    let raw = reader
        .read_bytes(32)
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
    UInt256::from_bytes(&raw).map_err(|e| SidecarCodecError::Payload(e.to_string()))
}

/// Encodes a [`SidecarRequest`] into a checksummed binary frame.
pub fn encode_sidecar_request(req: &SidecarRequest) -> Result<Vec<u8>, SidecarCodecError> {
    let mut w = BinaryWriter::new();
    match req {
        SidecarRequest::GetStateRange {
            root_hash,
            origin,
            max_entries,
        } => {
            w.write_u8(TAG_GET_STATE_RANGE)
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
            w.write_bytes(root_hash.as_ref())
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
            write_bytes(&mut w, origin)?;
            w.write_u32(*max_entries)
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
        }
    }
    wrap_frame(&w.into_bytes())
}

/// Decodes and integrity-checks a [`SidecarRequest`] frame.
pub fn decode_sidecar_request(frame: &[u8]) -> Result<SidecarRequest, SidecarCodecError> {
    let payload = unwrap_frame(frame)?;
    let mut r = MemoryReader::new(payload);
    let tag = r
        .read_u8()
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
    if tag != TAG_GET_STATE_RANGE {
        return Err(SidecarCodecError::Payload(format!(
            "unexpected request tag {tag}"
        )));
    }
    let root_hash = read_hash(&mut r)?;
    let origin = read_bytes(&mut r)?;
    let max_entries = r
        .read_uint32()
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
    if r.position() != payload.len() {
        return Err(SidecarCodecError::Payload(
            "trailing bytes in sidecar request".to_string(),
        ));
    }
    Ok(SidecarRequest::GetStateRange {
        root_hash,
        origin,
        max_entries,
    })
}

/// Encodes a [`SidecarResponse`] into a checksummed binary frame.
pub fn encode_sidecar_response(resp: &SidecarResponse) -> Result<Vec<u8>, SidecarCodecError> {
    let mut w = BinaryWriter::new();
    match resp {
        SidecarResponse::StateRange {
            root_hash,
            origin,
            entries,
            proof_nodes,
            is_complete_tail,
        } => {
            if entries.len() > MAX_RANGE_PROOF_ENTRIES || proof_nodes.len() > MAX_RANGE_PROOF_NODES
            {
                return Err(SidecarCodecError::Oversized);
            }
            w.write_u8(TAG_STATE_RANGE)
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
            w.write_bytes(root_hash.as_ref())
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
            write_bytes(&mut w, origin)?;
            w.write_u32(entries.len() as u32)
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
            for (k, v) in entries {
                write_bytes(&mut w, k)?;
                write_bytes(&mut w, v)?;
            }
            w.write_u32(proof_nodes.len() as u32)
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
            for node in proof_nodes {
                write_bytes(&mut w, node)?;
            }
            w.write_u8(u8::from(*is_complete_tail))
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
        }
        SidecarResponse::UnsupportedRoot { root_hash } => {
            w.write_u8(TAG_UNSUPPORTED_ROOT)
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
            w.write_bytes(root_hash.as_ref())
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
        }
    }
    wrap_frame(&w.into_bytes())
}

/// Decodes and integrity-checks a [`SidecarResponse`] frame.
pub fn decode_sidecar_response(frame: &[u8]) -> Result<SidecarResponse, SidecarCodecError> {
    let payload = unwrap_frame(frame)?;
    let mut r = MemoryReader::new(payload);
    let tag = r
        .read_u8()
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
    let resp = match tag {
        TAG_STATE_RANGE => {
            let root_hash = read_hash(&mut r)?;
            let origin = read_bytes(&mut r)?;
            let entry_count = r
                .read_uint32()
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?
                as usize;
            if entry_count > MAX_RANGE_PROOF_ENTRIES {
                return Err(SidecarCodecError::Oversized);
            }
            let mut entries = Vec::with_capacity(entry_count.min(256));
            for _ in 0..entry_count {
                entries.push((read_bytes(&mut r)?, read_bytes(&mut r)?));
            }
            let node_count = r
                .read_uint32()
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?
                as usize;
            if node_count > MAX_RANGE_PROOF_NODES {
                return Err(SidecarCodecError::Oversized);
            }
            let mut proof_nodes = Vec::with_capacity(node_count.min(64));
            for _ in 0..node_count {
                proof_nodes.push(read_bytes(&mut r)?);
            }
            let tail = r
                .read_u8()
                .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
            let is_complete_tail = match tail {
                0 => false,
                1 => true,
                other => {
                    return Err(SidecarCodecError::Payload(format!(
                        "invalid is_complete_tail byte {other}"
                    )));
                }
            };
            SidecarResponse::StateRange {
                root_hash,
                origin,
                entries,
                proof_nodes,
                is_complete_tail,
            }
        }
        TAG_UNSUPPORTED_ROOT => SidecarResponse::UnsupportedRoot {
            root_hash: read_hash(&mut r)?,
        },
        other => {
            return Err(SidecarCodecError::Payload(format!(
                "unexpected response tag {other}"
            )));
        }
    };
    if r.position() != payload.len() {
        return Err(SidecarCodecError::Payload(
            "trailing bytes in sidecar response".to_string(),
        ));
    }
    Ok(resp)
}

/// Hard cap on inbound sidecar request payload bytes (`GetStateRange` is small).
pub const MAX_SIDECAR_REQUEST_FRAME_BYTES: usize = 4 * 1024;

/// Reads a single checksummed sidecar frame from `reader`, checking magic,
/// version, and `max_payload_bytes` before allocating payload memory.
pub fn read_sidecar_frame_bounded<R: std::io::Read>(
    reader: &mut R,
    max_payload_bytes: usize,
) -> Result<Vec<u8>, SidecarCodecError> {
    let mut header = [0u8; HEADER_BYTES];
    reader
        .read_exact(&mut header)
        .map_err(|_| SidecarCodecError::Truncated)?;
    if header[0..4] != SIDECAR_MAGIC {
        return Err(SidecarCodecError::BadMagic);
    }
    if header[4] != SIDECAR_PROTOCOL_VERSION {
        return Err(SidecarCodecError::UnsupportedVersion(header[4]));
    }
    let payload_len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if payload_len > max_payload_bytes {
        return Err(SidecarCodecError::Oversized);
    }
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload_len);
    frame.extend_from_slice(&header);
    frame.resize(HEADER_BYTES + payload_len, 0);
    reader
        .read_exact(&mut frame[HEADER_BYTES..])
        .map_err(|_| SidecarCodecError::Truncated)?;
    let _ = unwrap_frame(&frame)?;
    Ok(frame)
}

/// Reads a single checksummed sidecar frame from `reader`, checking magic,
/// version, and [`MAX_SIDECAR_FRAME_BYTES`] before allocating payload memory.
pub fn read_sidecar_frame<R: std::io::Read>(reader: &mut R) -> Result<Vec<u8>, SidecarCodecError> {
    read_sidecar_frame_bounded(reader, MAX_SIDECAR_FRAME_BYTES)
}

/// Writes an encoded sidecar frame to `writer` and flushes it.
pub fn write_sidecar_frame<W: std::io::Write>(
    writer: &mut W,
    frame: &[u8],
) -> Result<(), SidecarCodecError> {
    let _ = unwrap_frame(frame)?;
    writer
        .write_all(frame)
        .and_then(|()| writer.flush())
        .map_err(|e| SidecarCodecError::Payload(format!("sidecar write failed: {e}")))
}

/// Serves one `Extension0` sidecar request/response exchange on `stream`.
pub fn serve_sidecar_connection<S, F>(stream: &mut S, handler: F) -> Result<(), SidecarCodecError>
where
    S: std::io::Read + std::io::Write,
    F: FnOnce(SidecarRequest) -> SidecarResponse,
{
    let frame = read_sidecar_frame_bounded(stream, MAX_SIDECAR_REQUEST_FRAME_BYTES)?;
    let req = decode_sidecar_request(&frame)?;
    let resp = handler(req);
    let resp_frame = encode_sidecar_response(&resp)?;
    write_sidecar_frame(stream, &resp_frame)
}

/// Connects to a sidecar-capable peer over TCP with explicit read/write timeouts
/// and executes one [`SidecarRequest`] / [`SidecarResponse`] exchange.
pub fn exchange_sidecar_request(
    addr: std::net::SocketAddr,
    request: &SidecarRequest,
    timeout: std::time::Duration,
) -> Result<SidecarResponse, SidecarCodecError> {
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| SidecarCodecError::Payload(format!("sidecar connect failed: {e}")))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let frame = encode_sidecar_request(request)?;
    write_sidecar_frame(&mut stream, &frame)?;
    let resp_frame = read_sidecar_frame(&mut stream)?;
    decode_sidecar_response(&resp_frame)
}

/// Executes one [`SidecarRequest`] against a local archive `StoreCache`.
///
/// Clamps `max_entries` into `1..=MAX_RANGE_PROOF_ENTRIES` and returns
/// [`SidecarResponse::UnsupportedRoot`] when the requested root is unavailable
/// locally (e.g., on pruned `PathTrie` nodes).
#[must_use]
pub fn handle_sidecar_request(
    store_cache: &neo_storage::persistence::StoreCache,
    request: SidecarRequest,
) -> SidecarResponse {
    match request {
        SidecarRequest::GetStateRange {
            root_hash,
            origin,
            max_entries,
        } => {
            let max_items = (max_entries as usize).clamp(1, MAX_RANGE_PROOF_ENTRIES);
            match crate::state_service::snap_sync::build_state_range_proof(
                store_cache,
                root_hash,
                &origin,
                max_items,
            ) {
                Ok(proof) => SidecarResponse::from_proof(root_hash, proof),
                Err(_) => SidecarResponse::UnsupportedRoot { root_hash },
            }
        }
    }
}

/// Summary statistics returned by [`sync_state_from_sidecar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SidecarSyncStats {
    /// Number of authenticated range-proof chunks fetched and applied.
    pub chunks_applied: usize,
    /// Total `(key, value)` state entries verified and written to the destination store.
    pub entries_applied: usize,
}

/// Streams and cryptographically verifies all state chunks anchored to
/// `trusted_root` from a sidecar-capable peer into `dst_store`.
///
/// Fails closed on unsupported root, mismatched root echo, non-advancing cursor,
/// proof verification error, or exceeding `max_chunks`.
pub fn sync_state_from_sidecar(
    addr: std::net::SocketAddr,
    dst_store: &std::sync::Arc<dyn neo_storage::persistence::Store>,
    trusted_root: UInt256,
    chunk_size: u32,
    max_chunks: usize,
    timeout: std::time::Duration,
) -> Result<SidecarSyncStats, SidecarCodecError> {
    sync_state_from_sidecar_with_progress(
        addr,
        dst_store,
        trusted_root,
        chunk_size,
        max_chunks,
        timeout,
        |_| {},
    )
}

/// Like [`sync_state_from_sidecar`], with cumulative counts after each
/// authenticated range and its cursor have been accepted. Neither the total
/// row count nor a block height is available from this protocol.
pub fn sync_state_from_sidecar_with_progress(
    addr: std::net::SocketAddr,
    dst_store: &std::sync::Arc<dyn neo_storage::persistence::Store>,
    trusted_root: UInt256,
    chunk_size: u32,
    max_chunks: usize,
    timeout: std::time::Duration,
    mut on_applied: impl FnMut(SidecarSyncStats),
) -> Result<SidecarSyncStats, SidecarCodecError> {
    let clamped_chunk = chunk_size.clamp(1, MAX_RANGE_PROOF_ENTRIES as u32);
    let mut origin = Vec::new();
    let mut stats = SidecarSyncStats::default();

    for _ in 0..max_chunks.max(1) {
        let resp = exchange_sidecar_request(
            addr,
            &SidecarRequest::GetStateRange {
                root_hash: trusted_root,
                origin: origin.clone(),
                max_entries: clamped_chunk,
            },
            timeout,
        )?;
        let Some((echoed_root, proof)) = resp.into_proof() else {
            return Err(SidecarCodecError::Payload(
                "sidecar peer does not hold the requested state root".to_string(),
            ));
        };
        if echoed_root != trusted_root {
            return Err(SidecarCodecError::Payload(
                "sidecar response echoed a mismatched state root".to_string(),
            ));
        }
        let chunk_entries = proof.entries.len();
        let next_cursor = crate::state_service::snap_sync::verify_and_apply_snap_range(
            dst_store,
            trusted_root,
            &origin,
            &proof,
        )
        .map_err(|e| SidecarCodecError::Payload(e.to_string()))?;
        if next_cursor.as_ref().is_some_and(|next| next <= &origin) {
            return Err(SidecarCodecError::Payload(
                "sidecar sync cursor failed to advance".to_string(),
            ));
        }
        stats.chunks_applied += 1;
        stats.entries_applied += chunk_entries;
        on_applied(stats);
        let Some(next) = next_cursor else {
            return Ok(stats);
        };
        origin = next;
    }
    Err(SidecarCodecError::Payload(format!(
        "sidecar sync exceeded max_chunks limit ({max_chunks})"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_tcp_exchange_round_trips_and_rejects_oversized_header() {
        let root = UInt256::from([0x22; 32]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            serve_sidecar_connection(&mut sock, |req| match req {
                SidecarRequest::GetStateRange {
                    root_hash, origin, ..
                } => SidecarResponse::from_proof(
                    root_hash,
                    StateRangeProof {
                        origin,
                        entries: vec![(vec![0, 0, 0, 1], vec![42])],
                        proof_nodes: vec![vec![0xBB]],
                        is_complete_tail: true,
                    },
                ),
            })
            .expect("serve sidecar");
        });

        let resp = exchange_sidecar_request(
            addr,
            &SidecarRequest::GetStateRange {
                root_hash: root,
                origin: vec![],
                max_entries: 64,
            },
            std::time::Duration::from_secs(5),
        )
        .expect("exchange");
        server.join().expect("join server");
        let (got_root, got_proof) = resp.into_proof().expect("proof");
        assert_eq!(got_root, root);
        assert_eq!(got_proof.entries, vec![(vec![0, 0, 0, 1], vec![42])]);

        // Oversized header must fail before allocating payload bytes.
        let mut fake = Vec::new();
        fake.extend_from_slice(&SIDECAR_MAGIC);
        fake.push(SIDECAR_PROTOCOL_VERSION);
        fake.extend_from_slice(&((MAX_SIDECAR_FRAME_BYTES as u32) + 1).to_le_bytes());
        fake.extend_from_slice(&[0u8; 4]);
        let mut cursor = std::io::Cursor::new(fake);
        assert_eq!(
            read_sidecar_frame(&mut cursor),
            Err(SidecarCodecError::Oversized)
        );
    }

    #[test]
    fn sidecar_serves_real_state_range_proof_and_applies_on_peer() {
        use neo_storage::persistence::providers::MemoryStore;
        use neo_storage::persistence::{Store, StoreCache};
        use neo_storage::types::{StorageItem, StorageKey};
        use std::sync::Arc;

        let src_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut src_sc = StoreCache::new_from_snapshot(src_store.snapshot());
        for i in 0u32..5 {
            src_sc
                .try_add(
                    StorageKey::new(7, i.to_be_bytes().to_vec()),
                    StorageItem::from_bytes(vec![i as u8 + 10]),
                )
                .expect("seed src");
        }
        src_sc.try_commit().expect("commit src");

        let (state_root, _stats) =
            crate::state_service::snap_sync::rebuild_mpt_from_plain_state(&src_store, 0, true)
                .expect("rebuild archive mpt");
        let root_hash = state_root.root_hash;
        let serve_sc = Arc::new(StoreCache::new(Arc::clone(&src_store)));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            serve_sidecar_connection(&mut sock, |req| handle_sidecar_request(&serve_sc, req))
                .expect("serve real proof");
        });

        let resp = exchange_sidecar_request(
            addr,
            &SidecarRequest::GetStateRange {
                root_hash,
                origin: Vec::new(),
                max_entries: 64,
            },
            std::time::Duration::from_secs(5),
        )
        .expect("exchange");
        server.join().expect("join server");

        let (got_root, proof) = resp.into_proof().expect("proof response");
        assert_eq!(got_root, root_hash);
        assert!(proof.is_complete_tail);

        let dst_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let next_cursor = crate::state_service::snap_sync::verify_and_apply_snap_range(
            &dst_store,
            root_hash,
            &[],
            &proof,
        )
        .expect("apply verified snap chunk");
        assert_eq!(next_cursor, None);
        let dst_snap = dst_store.snapshot();
        for i in 0u32..5 {
            let sk = StorageKey::new(7, i.to_be_bytes().to_vec());
            let item = dst_snap.try_get(&sk.to_array()).expect("applied key");
            assert_eq!(item.as_slice(), &[i as u8 + 10]);
        }
    }

    #[test]
    fn sidecar_sync_state_streams_multiple_verified_chunks() {
        use neo_storage::persistence::providers::MemoryStore;
        use neo_storage::persistence::{Store, StoreCache};
        use neo_storage::types::{StorageItem, StorageKey};
        use std::sync::Arc;

        let src_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut src_sc = StoreCache::new_from_snapshot(src_store.snapshot());
        for i in 0u32..15 {
            src_sc
                .try_add(
                    StorageKey::new(7, i.to_be_bytes().to_vec()),
                    StorageItem::from_bytes(vec![i as u8 + 1]),
                )
                .expect("seed src");
        }
        src_sc.try_commit().expect("commit src");

        let (state_root, _) =
            crate::state_service::snap_sync::rebuild_mpt_from_plain_state(&src_store, 0, true)
                .expect("rebuild archive mpt");
        let root_hash = state_root.root_hash;
        let serve_sc = Arc::new(StoreCache::new(Arc::clone(&src_store)));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().expect("accept chunk");
                serve_sidecar_connection(&mut sock, |req| handle_sidecar_request(&serve_sc, req))
                    .expect("serve chunk");
            }
        });

        let dst_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let stats = sync_state_from_sidecar(
            addr,
            &dst_store,
            root_hash,
            4,
            10,
            std::time::Duration::from_secs(5),
        )
        .expect("multi-chunk sync");
        server.join().expect("join server");
        assert_eq!(stats.chunks_applied, 4);
        assert_eq!(stats.entries_applied, 15);
        let dst_snap = dst_store.snapshot();
        for i in 0u32..15 {
            let sk = StorageKey::new(7, i.to_be_bytes().to_vec());
            let item = dst_snap.try_get(&sk.to_array()).expect("applied key");
            assert_eq!(item.as_slice(), &[i as u8 + 1]);
        }
    }

    #[test]
    fn sidecar_frame_round_trips_and_rejects_tamper_version_and_truncation() {
        let root = UInt256::from([0x11; 32]);
        let req = SidecarRequest::GetStateRange {
            root_hash: root,
            origin: vec![0x01, 0x02],
            max_entries: 1024,
        };
        let encoded = encode_sidecar_request(&req).expect("encode req");
        assert_eq!(decode_sidecar_request(&encoded).expect("decode req"), req);

        // Tampered payload byte trips SHA-256 tag.
        let mut tampered = encoded.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert_eq!(
            decode_sidecar_request(&tampered),
            Err(SidecarCodecError::BadChecksum)
        );

        // Wrong protocol version fails closed.
        let mut bad_ver = encoded.clone();
        bad_ver[4] = 99;
        assert_eq!(
            decode_sidecar_request(&bad_ver),
            Err(SidecarCodecError::UnsupportedVersion(99))
        );

        // Truncated header fails closed.
        assert_eq!(
            decode_sidecar_request(&encoded[..4]),
            Err(SidecarCodecError::Truncated)
        );

        let resp = SidecarResponse::from_proof(
            root,
            StateRangeProof {
                origin: vec![],
                entries: vec![(vec![1, 2, 3, 4], vec![9])],
                proof_nodes: vec![vec![0xAA]],
                is_complete_tail: true,
            },
        );
        let resp_bytes = encode_sidecar_response(&resp).expect("encode resp");
        let resp_dec = decode_sidecar_response(&resp_bytes).expect("decode resp");
        let (got_root, got_proof) = resp_dec.into_proof().expect("proof");
        assert_eq!(got_root, root);
        assert!(got_proof.is_complete_tail);

        let unsupported = SidecarResponse::UnsupportedRoot { root_hash: root };
        let u_bytes = encode_sidecar_response(&unsupported).expect("encode unsupported");
        assert_eq!(decode_sidecar_response(&u_bytes).expect("dec"), unsupported);
    }

    #[test]
    fn test_sidecar_rejects_oversized_request_frame() {
        let mut hdr = [0u8; HEADER_BYTES];
        hdr[0..4].copy_from_slice(&SIDECAR_MAGIC);
        hdr[4] = SIDECAR_PROTOCOL_VERSION;
        let len = (MAX_SIDECAR_REQUEST_FRAME_BYTES as u32) + 1;
        hdr[5..9].copy_from_slice(&len.to_le_bytes());
        let mut cursor = std::io::Cursor::new(hdr.to_vec());
        let err = serve_sidecar_connection(&mut cursor, |_| SidecarResponse::UnsupportedRoot {
            root_hash: UInt256::zero(),
        })
        .unwrap_err();
        assert_eq!(err, SidecarCodecError::Oversized);
    }
}
