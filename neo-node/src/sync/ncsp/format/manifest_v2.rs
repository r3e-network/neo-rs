//! `NCSP v2` section 1 manifest codec.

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

/// `NCSP v2` Section 1 manifest.
#[derive(Debug, Clone)]
pub(crate) struct NcspV2Manifest {
    pub(crate) network_magic: u32,
    pub(crate) genesis_hash: UInt256,
    pub(crate) tip_height: u32,
    pub(crate) tip_header: Header,
    pub(crate) state_root: EpochRootAnchor,
    pub(crate) anchor_window_start: u32,
    pub(crate) window_prev_hash: UInt256,
    pub(crate) total_state_entries: u64,
    pub(crate) total_ledger_records: u64,
}

impl NcspV2Manifest {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut bw = BinaryWriter::with_capacity(1024);
        bw.write_u32(self.network_magic)?;
        bw.write_bytes(self.genesis_hash.as_ref())?;
        bw.write_u32(self.tip_height)?;
        self.tip_header
            .serialize(&mut bw)
            .map_err(|e| anyhow::anyhow!("serialize tip_header: {e}"))?;
        bw.write_u32(self.state_root.height)?;
        bw.write_bytes(self.state_root.root_hash.as_ref())?;
        match &self.state_root.witness {
            Some(w) => {
                bw.write_byte(1)?;
                w.serialize(&mut bw)
                    .map_err(|e| anyhow::anyhow!("serialize state-root witness: {e}"))?;
            }
            None => bw.write_byte(0)?,
        }
        bw.write_u32(self.anchor_window_start)?;
        bw.write_bytes(self.window_prev_hash.as_ref())?;
        bw.write_u64(self.total_state_entries)?;
        bw.write_u64(self.total_ledger_records)?;
        Ok(bw.into_bytes())
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = MemoryReader::new(bytes);
        let network_magic = r.read_u32()?;
        let genesis_hash = read_uint256(&mut r)?;
        let tip_height = r.read_u32()?;
        let tip_header = <Header as Serializable>::deserialize(&mut r)
            .map_err(|e| anyhow::anyhow!("deserialize tip_header: {e}"))?;
        let root_height = r.read_u32()?;
        let root_hash = read_uint256(&mut r)?;
        let witness = match r.read_u8()? {
            0 => None,
            1 => Some(
                <Witness as Serializable>::deserialize(&mut r)
                    .map_err(|e| anyhow::anyhow!("deserialize state-root witness: {e}"))?,
            ),
            other => bail!("invalid NCSP v2 state-root witness tag {other}"),
        };
        let anchor_window_start = r.read_u32()?;
        let window_prev_hash = read_uint256(&mut r)?;
        let total_state_entries = r.read_u64()?;
        let total_ledger_records = r.read_u64()?;
        if r.position() != bytes.len() {
            bail!("trailing bytes in NCSP v2 manifest");
        }
        if tip_header.index() != tip_height {
            bail!(
                "NCSP v2 tip_header index {} does not match tip_height {tip_height}",
                tip_header.index()
            );
        }
        if root_height != tip_height {
            bail!("NCSP v2 state-root height {root_height} does not match tip_height {tip_height}");
        }
        if anchor_window_start == 0 || anchor_window_start > tip_height {
            bail!("NCSP v2 anchor_window_start {anchor_window_start} is outside 1..={tip_height}");
        }
        Ok(Self {
            network_magic,
            genesis_hash,
            tip_height,
            tip_header,
            state_root: EpochRootAnchor {
                height: root_height,
                root_hash,
                witness,
            },
            anchor_window_start,
            window_prev_hash,
            total_state_entries,
            total_ledger_records,
        })
    }
}
