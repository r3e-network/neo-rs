//! In-memory assembly of `NCSP v3` cutoff anchor window headers and ledger payload.

use super::constants::{
    ANCHOR_KIND_BLOCKS, ANCHOR_KIND_HISTORY, ANCHOR_KIND_STUB, ANCHOR_KIND_WINDOW_TX,
};
use crate::sync::ncsp::format::CutoffManifest;
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_protocol::payloads::Block;
use std::collections::HashMap;

pub(in crate::sync::ncsp) struct CompactPayload {
    // Store headers once, in the final block allocation. Most anchor blocks
    // are empty. Only non-empty ones need a list of pending transaction hashes.
    blocks: Vec<(Block, Vec<u8>)>,
    pending: Vec<(usize, Vec<UInt256>)>,
    pub(super) window_txs: Vec<crate::sync::ncsp::window_codec::WindowTx>,
    pub(super) historical: Vec<crate::sync::ncsp::window_codec::HistoricalHash>,
    pub(super) stubs: Vec<crate::sync::ncsp::window_codec::ConflictStub>,
}

impl CompactPayload {
    pub(in crate::sync::ncsp) fn new() -> Self {
        Self {
            blocks: Vec::new(),
            pending: Vec::new(),
            window_txs: Vec::new(),
            historical: Vec::new(),
            stubs: Vec::new(),
        }
    }

    pub(in crate::sync::ncsp) fn ingest(
        &mut self,
        manifest: &CutoffManifest,
        kind: u8,
        raw: &[u8],
    ) -> Result<()> {
        match kind {
            ANCHOR_KIND_BLOCKS => {
                if raw.len() < 4 {
                    bail!("NCSP v3 header frame is truncated");
                }
                let start = u32::from_le_bytes(raw[0..4].try_into().unwrap());
                let parent = if start == 0 {
                    if !self.blocks.is_empty() {
                        bail!("duplicate NCSP v3 genesis header frame");
                    }
                    UInt256::zero()
                } else if start == manifest.anchor_window_start {
                    manifest.window_prev_hash
                } else if let Some((prev, _)) = self.blocks.last() {
                    if prev.index().checked_add(1) != Some(start) {
                        bail!(
                            "NCSP v3 header frame starts at {start}, previous header is {}",
                            prev.index()
                        );
                    }
                    prev.hash()
                } else {
                    bail!("NCSP v3 header frame starts at {start} without a parent");
                };
                let headers = crate::sync::ncsp::window_codec::decode_header_columns(raw, parent)?;
                // Exactly one genesis block, plus the inclusive retained window.
                // Bound growth by both what was decoded and what was declared.
                let expected = u64::from(manifest.cutoff_height)
                    .checked_sub(u64::from(manifest.anchor_window_start))
                    .ok_or_else(|| anyhow::anyhow!("invalid NCSP v3 anchor window"))?
                    + 2;
                let count = self
                    .blocks
                    .len()
                    .checked_add(headers.len())
                    .ok_or_else(|| anyhow::anyhow!("NCSP v3 anchor count overflow"))?;
                if count as u64 > expected {
                    bail!("NCSP v3 header count exceeds the declared anchor window");
                }
                if count > self.blocks.capacity() {
                    let next = self.blocks.capacity().saturating_mul(2).max(count);
                    let capped = next.min(usize::try_from(expected).unwrap_or(usize::MAX));
                    self.blocks.try_reserve_exact(capped - self.blocks.len())?;
                }
                for (header, hashes) in headers {
                    if !hashes.is_empty() {
                        self.pending.push((self.blocks.len(), hashes));
                    }
                    self.blocks
                        .push((Block::from_parts(header, Vec::new()), Vec::new()));
                }
            }
            ANCHOR_KIND_WINDOW_TX => {
                self.window_txs
                    .extend(crate::sync::ncsp::window_codec::decode_window_txs(raw)?);
            }
            ANCHOR_KIND_HISTORY => {
                let decoded = crate::sync::ncsp::window_codec::decode_historical_hashes(raw)?;
                if let (Some(prev), Some(next)) = (self.historical.last(), decoded.first())
                    && next.hash <= prev.hash
                {
                    bail!("NCSP v3 historical hashes are not strictly ascending");
                }
                self.historical.extend(decoded);
            }
            ANCHOR_KIND_STUB => {
                self.stubs
                    .extend(crate::sync::ncsp::window_codec::decode_conflict_stubs(raw)?);
            }
            other => bail!("unexpected NCSP v3 section 5 kind {other}"),
        }
        Ok(())
    }

    pub(in crate::sync::ncsp) fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub(in crate::sync::ncsp) fn ledger_count(&self) -> usize {
        self.historical.len() + self.window_txs.len() + self.stubs.len()
    }

    /// After ingest has checked the numeric wire order (and thus uniqueness),
    /// group writes by the actual little-endian key bytes. Adjacent batches
    /// then visit adjacent ledger pages. Stubs and full transactions keep their
    /// original order and still supersede historical rows.
    pub(in crate::sync::ncsp) fn sort_history_for_storage(&mut self) {
        use rayon::slice::ParallelSliceMut;
        self.historical
            .par_sort_unstable_by(|a, b| a.hash.as_byte_slice().cmp(b.hash.as_byte_slice()));
    }

    /// Consume the header and transaction columns, keeping only the compact
    /// ledger records for bootstrap. The caller checks the assembled window.
    pub(in crate::sync::ncsp) fn take_window(&mut self) -> Result<Vec<(Block, Vec<u8>)>> {
        let mut by_hash = HashMap::with_capacity(self.window_txs.len());
        for tx in std::mem::take(&mut self.window_txs) {
            let hash = tx.hash;
            if by_hash.insert(hash, tx).is_some() {
                bail!("duplicate NCSP v3 window transaction {hash}");
            }
        }
        let mut blocks = std::mem::take(&mut self.blocks);
        for (index, hashes) in std::mem::take(&mut self.pending) {
            let (block, vm_states) = &mut blocks[index];
            block.transactions.reserve_exact(hashes.len());
            vm_states.reserve_exact(hashes.len());
            for hash in &hashes {
                let record = by_hash.remove(hash).ok_or_else(|| {
                    anyhow::anyhow!("NCSP v3 window is missing transaction {hash}")
                })?;
                if record.height != block.index() {
                    bail!(
                        "NCSP v3 transaction {hash} height {} does not match block {}",
                        record.height,
                        block.index()
                    );
                }
                block.transactions.push(
                    crate::sync::ncsp::window_codec::transaction_from_unsigned(
                        &record.unsigned,
                        hash,
                    )?,
                );
                vm_states.push(record.vm_state);
            }
        }
        if !by_hash.is_empty() {
            bail!("NCSP v3 window transactions are not referenced by any header");
        }
        Ok(blocks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::ncsp::format::EpochRootAnchor;
    use crate::sync::ncsp::window_codec::{
        HistoricalHash, encode_header_columns, encode_historical_hashes,
    };

    fn cutoff() -> CutoffManifest {
        let mut header = Block::new().header;
        header.set_index(8);
        CutoffManifest {
            genesis_hash: UInt256::zero(),
            cutoff_height: 8,
            cutoff_header: header,
            state_root: EpochRootAnchor {
                height: 8,
                root_hash: UInt256::zero(),
                witness: None,
            },
            anchor_window_start: 7,
            window_prev_hash: UInt256::from([2; 32]),
        }
    }

    fn frame(index: u32, hashes: Vec<UInt256>) -> Vec<u8> {
        let mut header = Block::new().header;
        header.set_index(index);
        encode_header_columns(&[header], &[hashes]).unwrap()
    }

    #[test]
    fn sparse_window_tracks_only_nonempty_blocks_and_bounds_header_count() {
        let manifest = cutoff();
        for has_tx in [false, true] {
            let mut payload = CompactPayload::new();
            for i in [0, 7, 8] {
                let hashes = if has_tx && i == 7 {
                    vec![UInt256::from([7; 32])]
                } else {
                    vec![]
                };
                payload
                    .ingest(&manifest, ANCHOR_KIND_BLOCKS, &frame(i, hashes))
                    .unwrap();
            }
            assert_eq!(payload.pending.len(), usize::from(has_tx));
            let extra = payload
                .ingest(&manifest, ANCHOR_KIND_BLOCKS, &frame(9, vec![]))
                .unwrap_err();
            assert!(
                extra
                    .to_string()
                    .contains("exceeds the declared anchor window")
            );
            assert_eq!(payload.blocks.len(), 3);
            if has_tx {
                assert_eq!(payload.pending[0].0, 1);
                let err = payload.take_window().unwrap_err();
                assert!(err.to_string().contains("missing transaction"));
            } else {
                let blocks = payload.take_window().unwrap();
                assert_eq!(blocks[0].0.index(), 0);
                assert_eq!(blocks[1].0.prev_hash(), &manifest.window_prev_hash);
                assert_eq!(blocks[2].0.prev_hash(), &blocks[1].0.hash());
                assert!(
                    blocks
                        .iter()
                        .all(|(b, states)| b.transactions.is_empty() && states.is_empty())
                );
            }
            assert!(payload.blocks.is_empty() && payload.pending.is_empty());
        }
    }

    #[test]
    fn history_requires_numeric_wire_order_before_sorting_storage_keys() {
        let mut low = [0; 32];
        let mut high = [0; 32];
        low[0] = 2;
        high[31] = 1;
        let a = HistoricalHash {
            hash: UInt256::from(low),
            height: 4,
        };
        let b = HistoricalHash {
            hash: UInt256::from(high),
            height: 5,
        };
        assert!(a.hash < b.hash && low > high);
        let manifest = cutoff();
        let mut payload = CompactPayload::new();
        let first = encode_historical_hashes(std::slice::from_ref(&a)).unwrap();
        let second = encode_historical_hashes(std::slice::from_ref(&b)).unwrap();
        for frame in [&first, &second] {
            payload
                .ingest(&manifest, ANCHOR_KIND_HISTORY, frame)
                .unwrap();
        }
        for bad in [&first, &second] {
            assert!(payload.ingest(&manifest, ANCHOR_KIND_HISTORY, bad).is_err());
        }
        payload.sort_history_for_storage();
        assert_eq!(payload.historical.len(), 2);
        let mut rows = payload.historical.iter().map(|r| {
            let key = neo_execution::LedgerContract::transaction_storage_key_static(&r.hash);
            (key.to_array(), r.height)
        });
        let (first_key, first_height) = rows.next().unwrap();
        let (second_key, second_height) = rows.next().unwrap();
        assert!(first_key < second_key);
        assert_eq!((first_height, second_height), (5, 4));
    }
}
