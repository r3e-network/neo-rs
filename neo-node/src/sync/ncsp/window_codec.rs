//! Columnar `NCSP v3` window headers and compact ledger records.

use anyhow::{Result, bail};
use neo_cryptography::MerkleTree;
use neo_primitives::codec::{BinaryWriter, MemoryReader};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::{Block, Header, Transaction};
use neo_protocol::witness::Witness;

const WINDOW_FRAME_BLOCKS: usize = 65_536;

#[derive(Debug, Clone)]
pub(crate) struct WindowTx {
    pub hash: UInt256,
    pub height: u32,
    pub vm_state: u8,
    pub unsigned: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) struct HistoricalHash {
    pub hash: UInt256,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct ConflictStub {
    pub hash: UInt256,
    pub signer: UInt160,
    pub height: u32,
}

pub(crate) fn encode_header_columns(
    headers: &[Header],
    tx_hashes: &[Vec<UInt256>],
) -> Result<Vec<u8>> {
    if headers.is_empty() || headers.len() != tx_hashes.len() {
        bail!("NCSP v3 header column count mismatch");
    }
    if headers.len() > WINDOW_FRAME_BLOCKS {
        bail!("NCSP v3 header frame exceeds {WINDOW_FRAME_BLOCKS} blocks");
    }
    let mut bw = BinaryWriter::with_capacity(headers.len().saturating_mul(16));
    bw.write_u32(headers[0].index())?;
    bw.write_u32(headers.len() as u32)?;
    bw.write_u64(headers[0].timestamp())?;

    let mut versions: Vec<(u32, u32)> = Vec::new();
    for header in headers {
        if let Some((run, last)) = versions.last_mut() {
            if *last == header.version() {
                *run += 1;
            } else {
                versions.push((1, header.version()));
            }
        } else {
            versions.push((1, header.version()));
        }
    }
    bw.write_var_uint(versions.len() as u64)?;
    for (run, version) in versions {
        bw.write_var_uint(u64::from(run))?;
        bw.write_u32(version)?;
    }

    for pair in headers.windows(2) {
        let delta = pair[1].timestamp() as i128 - pair[0].timestamp() as i128;
        let delta =
            i64::try_from(delta).map_err(|_| anyhow::anyhow!("timestamp delta overflow"))?;
        bw.write_i64(delta)?;
    }
    for header in headers {
        bw.write_u64(header.nonce())?;
    }
    bw.write_u8(headers[0].primary_index())?;
    for pair in headers.windows(2) {
        bw.write_u8(
            pair[1]
                .primary_index()
                .wrapping_sub(pair[0].primary_index()),
        )?;
    }

    let mut consensus: Vec<(u32, UInt160)> = Vec::new();
    for header in headers {
        let next = *header.next_consensus();
        if let Some((run, last)) = consensus.last_mut() {
            if *last == next {
                *run += 1;
            } else {
                consensus.push((1, next));
            }
        } else {
            consensus.push((1, next));
        }
    }
    bw.write_var_uint(consensus.len() as u64)?;
    for (run, next) in consensus {
        bw.write_var_uint(u64::from(run))?;
        bw.write_bytes(next.as_ref())?;
    }

    let mut bitmap = vec![0u8; headers.len().div_ceil(8)];
    for (i, hashes) in tx_hashes.iter().enumerate() {
        if !hashes.is_empty() {
            bitmap[i / 8] |= 1 << (i % 8);
        }
    }
    bw.write_bytes(&bitmap)?;
    for (header, hashes) in headers.iter().zip(tx_hashes) {
        if hashes.is_empty() {
            if header.merkle_root() != &UInt256::zero() {
                bail!(
                    "NCSP v3 empty block {} has a non-zero merkle root",
                    header.index()
                );
            }
            continue;
        }
        bw.write_bytes(header.merkle_root().as_ref())?;
        bw.write_var_uint(hashes.len() as u64)?;
        for hash in hashes {
            bw.write_bytes(hash.as_ref())?;
        }
    }
    Ok(bw.into_bytes())
}

pub(crate) fn decode_header_columns(
    raw: &[u8],
    parent_hash: UInt256,
) -> Result<Vec<(Header, Vec<UInt256>)>> {
    let mut r = MemoryReader::new(raw);
    let start = r.read_u32()?;
    let count = r.read_u32()? as usize;
    if count == 0 || count > WINDOW_FRAME_BLOCKS {
        bail!("NCSP v3 header frame count {count} is invalid");
    }
    let first_timestamp = r.read_u64()?;
    let version_runs = r.read_var_uint()? as usize;
    if version_runs > count {
        bail!("NCSP v3 version run count {version_runs} exceeds block count {count}");
    }
    let mut versions = Vec::with_capacity(count);
    for _ in 0..version_runs {
        let run = usize::try_from(r.read_var_uint()?)
            .map_err(|_| anyhow::anyhow!("NCSP v3 version run length overflow"))?;
        if run == 0 || run > count.saturating_sub(versions.len()) {
            bail!("NCSP v3 version run length {run} exceeds remaining block count");
        }
        let version = r.read_u32()?;
        versions.extend(std::iter::repeat_n(version, run));
    }
    if versions.len() != count {
        bail!("NCSP v3 version column length mismatch");
    }
    let mut timestamps = Vec::with_capacity(count);
    timestamps.push(first_timestamp);
    for _ in 1..count {
        let delta = r.read_i64()?;
        let next = (timestamps[timestamps.len() - 1] as i128) + i128::from(delta);
        timestamps.push(u64::try_from(next).map_err(|_| anyhow::anyhow!("timestamp overflow"))?);
    }
    let mut nonces = Vec::with_capacity(count);
    for _ in 0..count {
        nonces.push(r.read_u64()?);
    }
    let mut primary = Vec::with_capacity(count);
    primary.push(r.read_u8()?);
    for _ in 1..count {
        let delta = r.read_u8()?;
        primary.push(primary[primary.len() - 1].wrapping_add(delta));
    }
    let consensus_runs = r.read_var_uint()? as usize;
    if consensus_runs > count {
        bail!("NCSP v3 next-consensus run count {consensus_runs} exceeds block count {count}");
    }
    let mut consensus = Vec::with_capacity(count);
    for _ in 0..consensus_runs {
        let run = usize::try_from(r.read_var_uint()?)
            .map_err(|_| anyhow::anyhow!("NCSP v3 next-consensus run length overflow"))?;
        if run == 0 || run > count.saturating_sub(consensus.len()) {
            bail!("NCSP v3 next-consensus run length {run} exceeds remaining block count");
        }
        let bytes = r.read_bytes(20)?;
        let next =
            UInt160::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("next consensus: {e}"))?;
        consensus.extend(std::iter::repeat_n(next, run));
    }
    if consensus.len() != count {
        bail!("NCSP v3 next-consensus column length mismatch");
    }
    let bitmap = r.read_bytes(count.div_ceil(8))?;
    let mut prev = parent_hash;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let nonempty = bitmap[i / 8] & (1 << (i % 8)) != 0;
        let (merkle, hashes) = if nonempty {
            let merkle = read_hash(&mut r)?;
            let n = usize::try_from(r.read_var_uint()?)
                .map_err(|_| anyhow::anyhow!("NCSP v3 tx hash count overflow"))?;
            let max_possible = raw.len().saturating_sub(r.position()) / 32;
            if n > max_possible {
                bail!("NCSP v3 tx hash count {n} exceeds remaining frame bytes");
            }
            let mut hashes = Vec::with_capacity(n);
            for _ in 0..n {
                hashes.push(read_hash(&mut r)?);
            }
            (merkle, hashes)
        } else {
            (UInt256::zero(), Vec::new())
        };
        let height = start
            .checked_add(u32::try_from(i).map_err(|_| anyhow::anyhow!("block height overflow"))?)
            .ok_or_else(|| anyhow::anyhow!("NCSP v3 block height overflow"))?;
        let header = Header::from_parts(
            versions[i],
            prev,
            merkle,
            timestamps[i],
            nonces[i],
            height,
            primary[i],
            consensus[i],
            Witness::empty(),
            None,
        );
        prev = header.hash();
        out.push((header, hashes));
    }
    if r.position() != raw.len() {
        bail!("trailing bytes in NCSP v3 header columns");
    }
    Ok(out)
}

pub(crate) fn encode_window_txs(txs: &[WindowTx]) -> Result<Vec<u8>> {
    let mut bw = BinaryWriter::with_capacity(txs.len().saturating_mul(64));
    bw.write_var_uint(txs.len() as u64)?;
    for tx in txs {
        bw.write_bytes(tx.hash.as_ref())?;
        bw.write_u32(tx.height)?;
        bw.write_u8(tx.vm_state)?;
        bw.write_var_bytes(&tx.unsigned)?;
    }
    Ok(bw.into_bytes())
}

pub(crate) fn decode_window_txs(raw: &[u8]) -> Result<Vec<WindowTx>> {
    let mut r = MemoryReader::new(raw);
    let count = usize::try_from(r.read_var_uint()?)
        .map_err(|_| anyhow::anyhow!("NCSP v3 window tx count overflow"))?;
    // Each record needs at least 32 (hash) + 4 (height) + 1 (vm_state) + 1 (var_bytes len) = 38 bytes.
    let max_possible = raw.len().saturating_sub(r.position()) / 38;
    if count > max_possible {
        bail!("NCSP v3 window tx count {count} exceeds remaining frame bytes");
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let hash = read_hash(&mut r)?;
        let height = r.read_u32()?;
        let vm_state = r.read_u8()?;
        let unsigned =
            r.read_var_bytes(neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE)?;
        out.push(WindowTx {
            hash,
            height,
            vm_state,
            unsigned,
        });
    }
    if r.position() != raw.len() {
        bail!("trailing bytes in NCSP v3 window transactions");
    }
    Ok(out)
}

pub(crate) fn encode_historical_hashes(records: &[HistoricalHash]) -> Result<Vec<u8>> {
    let mut bw = BinaryWriter::with_capacity(records.len().saturating_mul(36));
    bw.write_var_uint(records.len() as u64)?;
    for record in records {
        bw.write_bytes(record.hash.as_ref())?;
        bw.write_u32(record.height)?;
    }
    Ok(bw.into_bytes())
}

pub(crate) fn decode_historical_hashes(raw: &[u8]) -> Result<Vec<HistoricalHash>> {
    let mut r = MemoryReader::new(raw);
    let count = usize::try_from(r.read_var_uint()?)
        .map_err(|_| anyhow::anyhow!("NCSP v3 historical hash count overflow"))?;
    let max_possible = raw.len().saturating_sub(r.position()) / 36;
    if count > max_possible {
        bail!("NCSP v3 historical hash count {count} exceeds remaining frame bytes");
    }
    let mut out = Vec::with_capacity(count);
    let mut prev: Option<UInt256> = None;
    for _ in 0..count {
        let hash = read_hash(&mut r)?;
        if let Some(prev_val) = prev
            && hash <= prev_val
        {
            bail!("NCSP v3 historical hashes are not strictly ascending");
        }
        prev = Some(hash);
        out.push(HistoricalHash {
            hash,
            height: r.read_u32()?,
        });
    }
    if r.position() != raw.len() {
        bail!("trailing bytes in NCSP v3 historical hashes");
    }
    Ok(out)
}

pub(crate) fn encode_conflict_stubs(stubs: &[ConflictStub]) -> Result<Vec<u8>> {
    let mut bw = BinaryWriter::with_capacity(stubs.len().saturating_mul(56));
    bw.write_var_uint(stubs.len() as u64)?;
    for stub in stubs {
        bw.write_bytes(stub.hash.as_ref())?;
        bw.write_bytes(stub.signer.as_ref())?;
        bw.write_u32(stub.height)?;
    }
    Ok(bw.into_bytes())
}

pub(crate) fn decode_conflict_stubs(raw: &[u8]) -> Result<Vec<ConflictStub>> {
    let mut r = MemoryReader::new(raw);
    let count = usize::try_from(r.read_var_uint()?)
        .map_err(|_| anyhow::anyhow!("NCSP v3 conflict stub count overflow"))?;
    let max_possible = raw.len().saturating_sub(r.position()) / 56;
    if count > max_possible {
        bail!("NCSP v3 conflict stub count {count} exceeds remaining frame bytes");
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let hash = read_hash(&mut r)?;
        let signer_bytes = r.read_bytes(20)?;
        let signer = UInt160::from_bytes(&signer_bytes)
            .map_err(|e| anyhow::anyhow!("conflict signer: {e}"))?;
        out.push(ConflictStub {
            hash,
            signer,
            height: r.read_u32()?,
        });
    }
    if r.position() != raw.len() {
        bail!("trailing bytes in NCSP v3 conflict stubs");
    }
    Ok(out)
}

pub(crate) fn transaction_from_unsigned(
    unsigned: &[u8],
    expected: &UInt256,
) -> Result<Transaction> {
    let mut tx = Transaction::from_unsigned_bytes(unsigned)
        .map_err(|e| anyhow::anyhow!("unsigned transaction: {e}"))?;
    let hash = tx
        .try_hash()
        .map_err(|e| anyhow::anyhow!("hash unsigned transaction: {e}"))?;
    if &hash != expected {
        bail!("NCSP v3 unsigned transaction hash mismatch");
    }
    let witnesses = tx.signers().len();
    tx.set_witnesses(vec![Witness::empty(); witnesses]);
    Ok(tx)
}

pub(crate) fn block_from_header(header: Header, txs: Vec<Transaction>) -> Result<Block> {
    let hashes: Vec<UInt256> = txs
        .iter()
        .map(|tx| {
            tx.try_hash()
                .map_err(|e| anyhow::anyhow!("hash window transaction: {e}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let merkle = if hashes.is_empty() {
        UInt256::zero()
    } else {
        MerkleTree::compute_root(&hashes).unwrap_or_else(UInt256::zero)
    };
    if header.merkle_root() != &merkle {
        bail!("NCSP v3 merkle root mismatch at height {}", header.index());
    }
    Ok(Block::from_parts(header, txs))
}

fn read_hash(r: &mut MemoryReader) -> Result<UInt256> {
    let bytes = r.read_bytes(32)?;
    UInt256::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("hash: {e}"))
}

pub(crate) fn unsigned_bytes(tx: &Transaction) -> Result<Vec<u8>> {
    let mut writer = BinaryWriter::new();
    tx.serialize_unsigned(&mut writer)
        .map_err(|e| anyhow::anyhow!("serialize unsigned transaction: {e}"))?;
    Ok(writer.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_columns_roundtrip_reconstructs_hashes() {
        let next = UInt160::zero();
        let first = Header::from_parts(
            0,
            UInt256::zero(),
            UInt256::zero(),
            1_000,
            7,
            0,
            0,
            next,
            Witness::empty(),
            None,
        );
        let second = Header::from_parts(
            0,
            first.hash(),
            UInt256::zero(),
            1_015,
            9,
            1,
            1,
            next,
            Witness::empty(),
            None,
        );
        let raw = encode_header_columns(&[first.clone(), second.clone()], &[vec![], vec![]])
            .expect("encode");
        let decoded = decode_header_columns(&raw, UInt256::zero()).expect("decode");
        assert_eq!(decoded[0].0.hash(), first.hash());
        assert_eq!(decoded[1].0.hash(), second.hash());
        assert_eq!(decoded[1].0.prev_hash(), &first.hash());
    }
}
