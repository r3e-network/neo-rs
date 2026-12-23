//! Section 2 ancient record encode and decode.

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

use super::manifest_v1::AncientRecord;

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
