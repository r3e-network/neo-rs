//! Section 7 full replayable tail blocks frame codec (`cutoff_height + 1 ..= tip_height`).

use crate::sync::ncsp::format::MAX_FRAME_UNCOMPRESSED_BYTES;
use anyhow::{Result, bail};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_protocol::payloads::Block;

pub(crate) fn encode_tail_blocks(blocks: &[Block]) -> Result<Vec<u8>> {
    let mut bw = BinaryWriter::with_capacity(4 + blocks.len().saturating_mul(256));
    bw.write_u32(
        u32::try_from(blocks.len())
            .map_err(|_| anyhow::anyhow!("NCSP v3 Section 7 frame exceeds u32 block count"))?,
    )?;
    for block in blocks {
        let mut block_bw = BinaryWriter::with_capacity(512);
        block
            .serialize(&mut block_bw)
            .map_err(|e| anyhow::anyhow!("serialize NCSP v3 tail block {}: {e}", block.index()))?;
        let raw_block = block_bw.into_bytes();
        if raw_block.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
            bail!(
                "NCSP v3 tail block {} ({} bytes) exceeds frame limit",
                block.index(),
                raw_block.len()
            );
        }
        bw.write_u32(raw_block.len() as u32)?;
        bw.write_bytes(&raw_block)?;
    }
    Ok(bw.into_bytes())
}

pub(crate) fn decode_tail_blocks(raw: &[u8]) -> Result<Vec<Block>> {
    let mut r = MemoryReader::new(raw);
    let count = r.read_u32()? as usize;
    let mut blocks = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let len = r.read_u32()? as usize;
        if len == 0 || len > MAX_FRAME_UNCOMPRESSED_BYTES {
            bail!("NCSP v3 tail block length {len} is invalid");
        }
        let slice = r.read_bytes(len)?;
        let mut block_reader = MemoryReader::new(&slice);
        let block = <Block as Serializable>::deserialize(&mut block_reader)
            .map_err(|e| anyhow::anyhow!("deserialize NCSP v3 tail block: {e}"))?;
        if block_reader.position() != slice.len() {
            bail!(
                "NCSP v3 tail block {} carries trailing bytes",
                block.index()
            );
        }
        blocks.push(block);
    }
    if r.position() != raw.len() {
        bail!("trailing bytes in NCSP v3 Section 7 tail blocks frame");
    }
    Ok(blocks)
}
