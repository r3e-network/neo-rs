//! Binary wire specification and codecs for `NCSP v1` (`.ncsp`).

use anyhow::{Context, Result, bail};
use neo_cryptography::Crypto;
use neo_primitives::codec::compression::{CompressionAlgorithm, compress_zstd_level, decompress};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::UnsignedHeader;
use neo_protocol::payloads::{Block, Header, Transaction};
use neo_protocol::witness::Witness;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

/// Magic bytes identifying an `NCSP v1` compact verifiable sync package.
pub(crate) const NCSP_MAGIC: [u8; 4] = *b"NCSP";
/// Current container format version.
pub(crate) const NCSP_VERSION: u8 = 1;
/// Fixed header size on disk in bytes.
pub(crate) const NCSP_HEADER_SIZE: usize = 20;

/// Manifest flag: Section 2 ancient folded frames are present.
pub(crate) const FLAG_HAS_ANCIENT_SECTION: u8 = 1 << 0;
/// Manifest flag: Section 3 traceable residual frames are present.
pub(crate) const FLAG_HAS_TRACEABLE_SECTION: u8 = 1 << 1;
/// Manifest flag: Phase-2 zkVM empty-chain proof is embedded in manifest.
pub(crate) const FLAG_HAS_ZK_PROOF: u8 = 1 << 2;

/// Stream record tag for a Section 2 Zstd-compressed frame.
pub(crate) const TAG_SECTION2_FRAME: u8 = 0x02;
/// Stream record tag for a Section 3 hybrid columnar residual frame.
pub(crate) const TAG_SECTION3_FRAME: u8 = 0x03;
/// Stream record tag terminating the package stream cleanly.
pub(crate) const TAG_EOF: u8 = 0xFF;

/// Section 2 ancient record tags.
pub(crate) const REC_EMPTY_SPAN: u8 = 0x00;
pub(crate) const REC_GENESIS_BLOCK: u8 = 0x01;
pub(crate) const REC_UNSIGNED_TX_BLOCK: u8 = 0x02;
pub(crate) const REC_EMPTY_SPAN_WITH_HASH: u8 = 0x03;

/// Default epoch `StateRoot` checkpoint interval (blocks).
pub(crate) const DEFAULT_EPOCH_INTERVAL: u32 = 50_000;
/// Default Zstd compression level for manifest and frames.
pub(crate) const DEFAULT_ZSTD_LEVEL: i32 = 3;
/// Maximum blocks packed into one Section 3 traceable residual frame.
pub(crate) const TRACEABLE_FRAME_BLOCKS: u32 = 65_536;
/// Maximum logical blocks covered by one Section 2 frame before flushing.
pub(crate) const ANCIENT_FRAME_MAX_LOGICAL_BLOCKS: u32 = 131_072;
/// Maximum uncompressed byte budget for one Section 2 frame before flushing.
pub(crate) const ANCIENT_FRAME_SOFT_BYTES: usize = 16 * 1024 * 1024;
/// Hard decode cap for manifest or any single compressed frame payload (64 MiB).
pub(crate) const MAX_FRAME_UNCOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Fixed 20-byte `NCSP v1` file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NcspFileHeader {
    pub(crate) version: u8,
    pub(crate) flags: u8,
    pub(crate) manifest_uncompressed_len: u32,
    pub(crate) manifest_compressed_len: u32,
    pub(crate) manifest_sha256_prefix4: [u8; 4],
}

impl NcspFileHeader {
    pub(crate) fn encode(self) -> [u8; NCSP_HEADER_SIZE] {
        let mut buf = [0u8; NCSP_HEADER_SIZE];
        buf[0..4].copy_from_slice(&NCSP_MAGIC);
        buf[4] = self.version;
        buf[5] = self.flags;
        // bytes 6..8 reserved = 0
        buf[8..12].copy_from_slice(&self.manifest_uncompressed_len.to_le_bytes());
        buf[12..16].copy_from_slice(&self.manifest_compressed_len.to_le_bytes());
        buf[16..20].copy_from_slice(&self.manifest_sha256_prefix4);
        buf
    }

    pub(crate) fn decode(buf: &[u8; NCSP_HEADER_SIZE]) -> Result<Self> {
        if buf[0..4] != NCSP_MAGIC {
            bail!("invalid NCSP magic bytes (expected 'NCSP')");
        }
        let version = buf[4];
        if version != NCSP_VERSION {
            bail!("unsupported NCSP version {version} (expected {NCSP_VERSION})");
        }
        let flags = buf[5];
        if buf[6] != 0 || buf[7] != 0 {
            bail!("non-zero reserved bytes in NCSP header");
        }
        let manifest_uncompressed_len = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let manifest_compressed_len = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if manifest_uncompressed_len as usize > MAX_FRAME_UNCOMPRESSED_BYTES
            || manifest_compressed_len as usize > MAX_FRAME_UNCOMPRESSED_BYTES
        {
            bail!("NCSP manifest size exceeds {MAX_FRAME_UNCOMPRESSED_BYTES} byte limit");
        }
        let mut manifest_sha256_prefix4 = [0u8; 4];
        manifest_sha256_prefix4.copy_from_slice(&buf[16..20]);
        Ok(Self {
            version,
            flags,
            manifest_uncompressed_len,
            manifest_compressed_len,
            manifest_sha256_prefix4,
        })
    }
}

/// Optional `StateRoot` checkpoint anchor embedded in Section 1 manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EpochRootAnchor {
    pub(crate) height: u32,
    pub(crate) root_hash: UInt256,
    pub(crate) witness: Option<Witness>,
}

/// Section 1 cryptographic trust anchor and epoch manifest.
#[derive(Debug, Clone)]
pub(crate) struct NcspManifest {
    pub(crate) network_magic: u32,
    pub(crate) genesis_hash: UInt256,
    pub(crate) start_height: u32,
    pub(crate) start_prev_hash: UInt256,
    pub(crate) tip_height: u32,
    pub(crate) traceable_window_start: u32,
    pub(crate) window_prev_hash: UInt256,
    pub(crate) tip_header: Header,
    pub(crate) epoch_roots: Vec<EpochRootAnchor>,
    pub(crate) referenced_empty_headers: Vec<UnsignedHeader>,
    pub(crate) zk_empty_chain_proof: Option<Vec<u8>>,
}

impl NcspManifest {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut bw = BinaryWriter::with_capacity(4096);
        bw.write_u32(self.network_magic)?;
        bw.write_bytes(self.genesis_hash.as_ref())?;
        bw.write_u32(self.start_height)?;
        bw.write_bytes(self.start_prev_hash.as_ref())?;
        bw.write_u32(self.tip_height)?;
        bw.write_u32(self.traceable_window_start)?;
        bw.write_bytes(self.window_prev_hash.as_ref())?;
        self.tip_header
            .serialize(&mut bw)
            .map_err(|e| anyhow::anyhow!("serialize tip_header: {e}"))?;

        let epoch_len =
            u32::try_from(self.epoch_roots.len()).context("epoch_roots count exceeds u32")?;
        bw.write_u32(epoch_len)?;
        for anchor in &self.epoch_roots {
            bw.write_u32(anchor.height)?;
            bw.write_bytes(anchor.root_hash.as_ref())?;
            match &anchor.witness {
                Some(w) => {
                    bw.write_byte(1)?;
                    w.serialize(&mut bw)
                        .map_err(|e| anyhow::anyhow!("serialize anchor witness: {e}"))?;
                }
                None => {
                    bw.write_byte(0)?;
                }
            }
        }

        let ref_len = u32::try_from(self.referenced_empty_headers.len())
            .context("referenced_empty_headers count exceeds u32")?;
        bw.write_u32(ref_len)?;
        for unsigned in &self.referenced_empty_headers {
            bw.write_bytes(&unsigned.to_bytes())?;
        }

        match &self.zk_empty_chain_proof {
            Some(proof) => {
                bw.write_byte(1)?;
                let plen = u32::try_from(proof.len()).context("zk proof length exceeds u32")?;
                bw.write_u32(plen)?;
                bw.write_bytes(proof)?;
            }
            None => {
                bw.write_byte(0)?;
            }
        }
        Ok(bw.into_bytes())
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = MemoryReader::new(bytes);
        let network_magic = r.read_u32()?;
        let genesis_hash = read_uint256(&mut r)?;
        let start_height = r.read_u32()?;
        let start_prev_hash = read_uint256(&mut r)?;
        let tip_height = r.read_u32()?;
        let traceable_window_start = r.read_u32()?;
        let window_prev_hash = read_uint256(&mut r)?;
        let tip_header = <Header as Serializable>::deserialize(&mut r)
            .map_err(|e| anyhow::anyhow!("deserialize tip_header: {e}"))?;

        let epoch_count = r.read_u32()? as usize;
        if epoch_count > 1_000_000 {
            bail!("NCSP manifest epoch_roots count {epoch_count} exceeds limit");
        }
        let mut epoch_roots = Vec::with_capacity(epoch_count.min(4096));
        for _ in 0..epoch_count {
            let height = r.read_u32()?;
            let root_hash = read_uint256(&mut r)?;
            let witness = match r.read_u8()? {
                0 => None,
                1 => Some(
                    <Witness as Serializable>::deserialize(&mut r)
                        .map_err(|e| anyhow::anyhow!("deserialize anchor witness: {e}"))?,
                ),
                other => bail!("invalid epoch anchor witness tag {other}"),
            };
            epoch_roots.push(EpochRootAnchor {
                height,
                root_hash,
                witness,
            });
        }

        let ref_count = r.read_u32()? as usize;
        if ref_count > 1_000_000 {
            bail!("NCSP manifest referenced_empty_headers count {ref_count} exceeds limit");
        }
        let mut referenced_empty_headers = Vec::with_capacity(ref_count.min(4096));
        for _ in 0..ref_count {
            let raw_bytes = r.read_bytes(UnsignedHeader::WIRE_SIZE)?;
            let arr: [u8; UnsignedHeader::WIRE_SIZE] = raw_bytes
                .as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("short unsigned header"))?;
            referenced_empty_headers.push(UnsignedHeader::from_bytes(&arr));
        }

        let zk_empty_chain_proof = match r.read_u8()? {
            0 => None,
            1 => {
                let plen = r.read_u32()? as usize;
                if plen > MAX_FRAME_UNCOMPRESSED_BYTES {
                    bail!("zk proof exceeds max size");
                }
                Some(r.read_bytes(plen)?)
            }
            other => bail!("invalid zk proof tag {other}"),
        };

        if r.position() != bytes.len() {
            bail!("trailing bytes in NCSP manifest");
        }
        if start_height > tip_height {
            bail!(
                "NCSP manifest invalid range: start_height {start_height} > tip_height {tip_height}"
            );
        }
        let mut prev_anchor_height: Option<u32> = None;
        for anchor in &epoch_roots {
            if anchor.height < start_height || anchor.height > tip_height {
                bail!(
                    "NCSP manifest epoch anchor height {} out of range {start_height}..={tip_height}",
                    anchor.height
                );
            }
            if let Some(prev) = prev_anchor_height
                && anchor.height <= prev
            {
                bail!(
                    "NCSP manifest epoch_roots must be strictly ascending (got {} after {prev})",
                    anchor.height
                );
            }
            prev_anchor_height = Some(anchor.height);
        }
        if traceable_window_start < start_height.max(1)
            || traceable_window_start > tip_height.saturating_add(1)
        {
            bail!(
                "NCSP manifest invalid traceable_window_start {traceable_window_start} for {start_height}..={tip_height}"
            );
        }
        Ok(Self {
            network_magic,
            genesis_hash,
            start_height,
            start_prev_hash,
            tip_height,
            traceable_window_start,
            window_prev_hash,
            tip_header,
            epoch_roots,
            referenced_empty_headers,
            zk_empty_chain_proof,
        })
    }
}

/// One record inside a Section 2 ancient folded frame.
#[derive(Debug, Clone)]
pub(crate) enum AncientRecord {
    EmptySpan {
        start_index: u32,
        count: u32,
        end_timestamp_ms: u64,
    },
    EmptySpanWithHash {
        start_index: u32,
        count: u32,
        end_timestamp_ms: u64,
        end_block_hash: UInt256,
    },
    GenesisBlock(Block),
    UnsignedTxBlock {
        unsigned_header: UnsignedHeader,
        transactions: Vec<Transaction>,
    },
}

pub(crate) fn encode_ancient_records(records: &[AncientRecord]) -> Result<Vec<u8>> {
    let mut bw = BinaryWriter::with_capacity(records.len().saturating_mul(64).min(4 * 1024 * 1024));
    let count = u32::try_from(records.len()).context("ancient frame record count overflows u32")?;
    bw.write_u32(count)?;
    for rec in records {
        match rec {
            AncientRecord::EmptySpan {
                start_index,
                count,
                end_timestamp_ms,
            } => {
                bw.write_byte(REC_EMPTY_SPAN)?;
                bw.write_u32(*start_index)?;
                bw.write_u32(*count)?;
                bw.write_u64(*end_timestamp_ms)?;
            }
            AncientRecord::EmptySpanWithHash {
                start_index,
                count,
                end_timestamp_ms,
                end_block_hash,
            } => {
                bw.write_byte(REC_EMPTY_SPAN_WITH_HASH)?;
                bw.write_u32(*start_index)?;
                bw.write_u32(*count)?;
                bw.write_u64(*end_timestamp_ms)?;
                bw.write_bytes(end_block_hash.as_ref())?;
            }
            AncientRecord::GenesisBlock(block) => {
                bw.write_byte(REC_GENESIS_BLOCK)?;
                block
                    .serialize(&mut bw)
                    .map_err(|e| anyhow::anyhow!("serialize genesis block: {e}"))?;
            }
            AncientRecord::UnsignedTxBlock {
                unsigned_header,
                transactions,
            } => {
                bw.write_byte(REC_UNSIGNED_TX_BLOCK)?;
                bw.write_bytes(&unsigned_header.to_bytes())?;
                let tx_count =
                    u32::try_from(transactions.len()).context("tx count overflows u32")?;
                bw.write_var_uint(u64::from(tx_count))?;
                for tx in transactions {
                    tx.serialize(&mut bw)
                        .map_err(|e| anyhow::anyhow!("serialize ancient tx: {e}"))?;
                }
            }
        }
    }
    Ok(bw.into_bytes())
}

pub(crate) fn decode_ancient_records(bytes: &[u8]) -> Result<Vec<AncientRecord>> {
    let mut r = MemoryReader::new(bytes);
    let count = r.read_u32()? as usize;
    if count > 2_000_000 {
        bail!("ancient frame record count {count} exceeds limit");
    }
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        match r.read_u8()? {
            REC_EMPTY_SPAN => {
                out.push(AncientRecord::EmptySpan {
                    start_index: r.read_u32()?,
                    count: r.read_u32()?,
                    end_timestamp_ms: r.read_u64()?,
                });
            }
            REC_EMPTY_SPAN_WITH_HASH => {
                out.push(AncientRecord::EmptySpanWithHash {
                    start_index: r.read_u32()?,
                    count: r.read_u32()?,
                    end_timestamp_ms: r.read_u64()?,
                    end_block_hash: read_uint256(&mut r)?,
                });
            }
            REC_GENESIS_BLOCK => {
                let block = <Block as Serializable>::deserialize(&mut r)
                    .map_err(|e| anyhow::anyhow!("deserialize genesis block: {e}"))?;
                out.push(AncientRecord::GenesisBlock(block));
            }
            REC_UNSIGNED_TX_BLOCK => {
                let raw = r.read_bytes(UnsignedHeader::WIRE_SIZE)?;
                let arr: [u8; UnsignedHeader::WIRE_SIZE] = raw
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("short unsigned header"))?;
                let unsigned_header = UnsignedHeader::from_bytes(&arr);
                let tx_count = r.read_var_uint()? as usize;
                if tx_count > 65_536 {
                    bail!("ancient tx block tx_count {tx_count} exceeds limit");
                }
                let mut transactions = Vec::with_capacity(tx_count.min(256));
                for _ in 0..tx_count {
                    transactions.push(
                        <Transaction as Serializable>::deserialize(&mut r)
                            .map_err(|e| anyhow::anyhow!("deserialize ancient tx: {e}"))?,
                    );
                }
                out.push(AncientRecord::UnsignedTxBlock {
                    unsigned_header,
                    transactions,
                });
            }
            other => bail!("unknown ancient record tag 0x{other:02x}"),
        }
    }
    if r.position() != bytes.len() {
        bail!("trailing bytes in Section 2 frame payload");
    }
    Ok(out)
}

/// Unpacked Section 3 hybrid columnar residual frame (`<= TRACEABLE_FRAME_BLOCKS` blocks).
#[derive(Debug, Clone)]
pub(crate) struct TraceableFrameData {
    pub(crate) frame_start_height: u32,
    pub(crate) frame_block_count: u32,
    pub(crate) first_timestamp: u64,
    pub(crate) non_empty_bitmap: Vec<u8>,
    pub(crate) versions_rle: Vec<(u32, u32)>,
    pub(crate) delta_timestamps: Vec<i64>,
    pub(crate) delta_primary_indices: Vec<u8>,
    pub(crate) next_consensus_rle: Vec<(u32, UInt160)>,
    pub(crate) raw_nonces: Vec<u64>,
    pub(crate) tx_lists: Vec<Vec<Transaction>>,
}

impl TraceableFrameData {
    pub(crate) fn encode_columns(&self) -> Result<Vec<u8>> {
        let count = self.frame_block_count as usize;
        if count == 0 {
            bail!("empty Section 3 frame");
        }
        let expected_bitmap = count.div_ceil(8);
        if self.non_empty_bitmap.len() != expected_bitmap {
            bail!("bitmap length mismatch");
        }
        if self.delta_timestamps.len() != count.saturating_sub(1) {
            bail!("delta_timestamps length mismatch");
        }
        if self.delta_primary_indices.len() != count {
            bail!("delta_primary_indices length mismatch");
        }
        if self.raw_nonces.len() != count {
            bail!("raw_nonces length mismatch");
        }

        let mut bw = BinaryWriter::with_capacity(count.saturating_mul(8));
        bw.write_u64(self.first_timestamp)?;
        bw.write_bytes(&self.non_empty_bitmap)?;

        bw.write_var_uint(self.versions_rle.len() as u64)?;
        for &(run_len, ver) in &self.versions_rle {
            bw.write_var_uint(u64::from(run_len))?;
            bw.write_u32(ver)?;
        }

        for &dt in &self.delta_timestamps {
            let zz = zigzag_encode(dt);
            bw.write_var_uint(zz)?;
        }

        bw.write_bytes(&self.delta_primary_indices)?;

        bw.write_var_uint(self.next_consensus_rle.len() as u64)?;
        for (run_len, nc) in &self.next_consensus_rle {
            bw.write_var_uint(u64::from(*run_len))?;
            bw.write_bytes(nc.as_ref())?;
        }

        bw.write_var_uint(self.tx_lists.len() as u64)?;
        for txs in &self.tx_lists {
            bw.write_var_uint(txs.len() as u64)?;
            for tx in txs {
                tx.serialize(&mut bw)
                    .map_err(|e| anyhow::anyhow!("serialize traceable tx: {e}"))?;
            }
        }
        Ok(bw.into_bytes())
    }

    pub(crate) fn decode_columns(
        frame_start_height: u32,
        frame_block_count: u32,
        raw_nonces: Vec<u64>,
        bytes: &[u8],
    ) -> Result<Self> {
        let count = frame_block_count as usize;
        if count == 0 || frame_block_count > TRACEABLE_FRAME_BLOCKS * 2 {
            bail!("invalid Section 3 frame block count {frame_block_count}");
        }
        if raw_nonces.len() != count {
            bail!("raw_nonces count mismatch");
        }
        let mut r = MemoryReader::new(bytes);
        let first_timestamp = r.read_u64()?;
        let bitmap_len = count.div_ceil(8);
        let non_empty_bitmap = r.read_bytes(bitmap_len)?;

        let ver_runs = r.read_var_uint()? as usize;
        if ver_runs > count {
            bail!("versions_rle run count exceeds frame blocks");
        }
        let mut versions_rle = Vec::with_capacity(ver_runs.min(64));
        let mut ver_total = 0u64;
        for _ in 0..ver_runs {
            let run_len = u32::try_from(r.read_var_uint()?)
                .map_err(|_| anyhow::anyhow!("version run_len overflow"))?;
            let ver = r.read_u32()?;
            ver_total = ver_total.saturating_add(u64::from(run_len));
            versions_rle.push((run_len, ver));
        }
        if ver_total != u64::from(frame_block_count) {
            bail!("versions_rle total {ver_total} != frame_block_count {frame_block_count}");
        }

        let dt_count = count.saturating_sub(1);
        let mut delta_timestamps = Vec::with_capacity(dt_count);
        for _ in 0..dt_count {
            delta_timestamps.push(zigzag_decode(r.read_var_uint()?));
        }

        let delta_primary_indices = r.read_bytes(count)?;

        let nc_runs = r.read_var_uint()? as usize;
        if nc_runs > count {
            bail!("next_consensus_rle run count exceeds frame blocks");
        }
        let mut next_consensus_rle = Vec::with_capacity(nc_runs.min(64));
        let mut nc_total = 0u64;
        for _ in 0..nc_runs {
            let run_len = u32::try_from(r.read_var_uint()?)
                .map_err(|_| anyhow::anyhow!("next_consensus run_len overflow"))?;
            let nc = read_uint160(&mut r)?;
            nc_total = nc_total.saturating_add(u64::from(run_len));
            next_consensus_rle.push((run_len, nc));
        }
        if nc_total != u64::from(frame_block_count) {
            bail!("next_consensus_rle total {nc_total} != frame_block_count {frame_block_count}");
        }

        let mut expected_non_empty = 0usize;
        for i in 0..count {
            if (non_empty_bitmap[i / 8] & (1 << (i & 7))) != 0 {
                expected_non_empty += 1;
            }
        }
        let tx_list_count = r.read_var_uint()? as usize;
        if tx_list_count != expected_non_empty {
            bail!("tx_lists count {tx_list_count} != bitmap popcount {expected_non_empty}");
        }
        let mut tx_lists = Vec::with_capacity(tx_list_count.min(4096));
        for _ in 0..tx_list_count {
            let tx_count = r.read_var_uint()? as usize;
            if tx_count > 65_536 {
                bail!("traceable block tx_count {tx_count} exceeds limit");
            }
            let mut txs = Vec::with_capacity(tx_count.min(64));
            for _ in 0..tx_count {
                txs.push(
                    <Transaction as Serializable>::deserialize(&mut r)
                        .map_err(|e| anyhow::anyhow!("deserialize traceable tx: {e}"))?,
                );
            }
            tx_lists.push(txs);
        }
        if r.position() != bytes.len() {
            bail!("trailing bytes in Section 3 frame payload");
        }

        Ok(Self {
            frame_start_height,
            frame_block_count,
            first_timestamp,
            non_empty_bitmap,
            versions_rle,
            delta_timestamps,
            delta_primary_indices,
            next_consensus_rle,
            raw_nonces,
            tx_lists,
        })
    }
}

#[inline]
pub(crate) fn zigzag_encode(val: i64) -> u64 {
    ((val << 1) ^ (val >> 63)) as u64
}

#[inline]
pub(crate) fn zigzag_decode(val: u64) -> i64 {
    ((val >> 1) as i64) ^ (-((val & 1) as i64))
}

#[inline]
pub(crate) fn sha256_prefix4(data: &[u8]) -> [u8; 4] {
    let digest = Crypto::sha256(data);
    [digest[0], digest[1], digest[2], digest[3]]
}

pub(crate) fn read_uint256(r: &mut MemoryReader) -> Result<UInt256> {
    let bytes = r.read_bytes(UInt256::LENGTH)?;
    UInt256::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("invalid UInt256: {e}"))
}

pub(crate) fn read_uint160(r: &mut MemoryReader) -> Result<UInt160> {
    let bytes = r.read_bytes(UInt160::LENGTH)?;
    UInt160::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("invalid UInt160: {e}"))
}

pub(crate) fn compress_payload(data: &[u8], level: i32) -> Result<Vec<u8>> {
    compress_zstd_level(data, level).map_err(|e| anyhow::anyhow!("zstd compress failed: {e}"))
}

pub(crate) fn decompress_payload(compressed: &[u8], expected_uncomp_len: usize) -> Result<Vec<u8>> {
    if expected_uncomp_len > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!(
            "NCSP frame uncompressed size {expected_uncomp_len} exceeds limit {MAX_FRAME_UNCOMPRESSED_BYTES}"
        );
    }
    let out = decompress(compressed, CompressionAlgorithm::Zstd, expected_uncomp_len)
        .map_err(|e| anyhow::anyhow!("zstd decompress failed: {e}"))?;
    if out.len() != expected_uncomp_len {
        bail!(
            "NCSP frame decompressed length mismatch: got {}, expected {expected_uncomp_len}",
            out.len()
        );
    }
    Ok(out)
}

pub(crate) fn write_manifest(
    w: &mut impl Write,
    manifest: &NcspManifest,
    flags: u8,
    zstd_level: i32,
) -> Result<u64> {
    let raw = manifest.encode()?;
    if raw.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP manifest exceeds max size");
    }
    let compressed = compress_payload(&raw, zstd_level)?;
    if compressed.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP compressed manifest exceeds max size");
    }
    let header = NcspFileHeader {
        version: NCSP_VERSION,
        flags,
        manifest_uncompressed_len: raw.len() as u32,
        manifest_compressed_len: compressed.len() as u32,
        manifest_sha256_prefix4: sha256_prefix4(&compressed),
    };
    w.write_all(&header.encode())?;
    w.write_all(&compressed)?;
    Ok((NCSP_HEADER_SIZE + compressed.len()) as u64)
}

pub(crate) fn read_manifest(r: &mut impl Read) -> Result<(NcspFileHeader, NcspManifest)> {
    let mut hdr_buf = [0u8; NCSP_HEADER_SIZE];
    r.read_exact(&mut hdr_buf)
        .context("read NCSP file header")?;
    let header = NcspFileHeader::decode(&hdr_buf)?;
    let mut compressed = vec![0u8; header.manifest_compressed_len as usize];
    r.read_exact(&mut compressed)
        .context("read NCSP compressed manifest")?;
    let got_tag = sha256_prefix4(&compressed);
    if got_tag != header.manifest_sha256_prefix4 {
        bail!("NCSP manifest SHA-256 tag mismatch");
    }
    let raw = decompress_payload(&compressed, header.manifest_uncompressed_len as usize)?;
    let manifest = NcspManifest::decode(&raw)?;
    if ((header.flags & FLAG_HAS_ZK_PROOF) != 0) != manifest.zk_empty_chain_proof.is_some() {
        bail!("NCSP header FLAG_HAS_ZK_PROOF disagrees with manifest payload");
    }
    Ok((header, manifest))
}

/// Returns `true` if `path` has a `.ncsp` extension or begins with the `NCSP` magic.
pub(crate) fn is_ncsp_file(path: &Path) -> Result<bool> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ncsp"))
    {
        return Ok(true);
    }
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    Ok(n == 4 && magic == NCSP_MAGIC)
}

/// Fast pre-flight validation of an `.ncsp` file header and manifest integrity tag.
pub(crate) fn verify_ncsp_file_header(path: &Path) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let (_hdr, _manifest) = read_manifest(&mut file)?;
    Ok(())
}
