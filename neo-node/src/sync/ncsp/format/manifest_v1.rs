//! `NCSP v1` section 1 manifest and ancient record types.

use super::codec::read_uint256;
use super::constants::*;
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

use super::header::EpochRootAnchor;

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
