//! Section 3 traceable residual frame codec.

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

use super::codec::{read_uint160, zigzag_decode, zigzag_encode};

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
