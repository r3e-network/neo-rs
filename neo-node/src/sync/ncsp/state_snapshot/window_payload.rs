//! In-memory assembly of `NCSP v3` cutoff anchor window headers and ledger payload.

use super::constants::{
    ANCHOR_KIND_BLOCKS, ANCHOR_KIND_HISTORY, ANCHOR_KIND_STUB, ANCHOR_KIND_WINDOW_TX,
};
use crate::sync::ncsp::format::CutoffManifest;
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_protocol::payloads::{Block, Header};
use std::collections::HashMap;

pub(in crate::sync::ncsp) struct CompactPayload {
    pub(super) headers: Vec<(Header, Vec<UInt256>)>,
    pub(super) window_txs: Vec<crate::sync::ncsp::window_codec::WindowTx>,
    pub(super) historical: Vec<crate::sync::ncsp::window_codec::HistoricalHash>,
    pub(super) stubs: Vec<crate::sync::ncsp::window_codec::ConflictStub>,
}

impl CompactPayload {
    pub(in crate::sync::ncsp) fn new() -> Self {
        Self {
            headers: Vec::new(),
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
                    if !self.headers.is_empty() {
                        bail!("duplicate NCSP v3 genesis header frame");
                    }
                    UInt256::zero()
                } else if start == manifest.anchor_window_start {
                    manifest.window_prev_hash
                } else if let Some((prev, _)) = self.headers.last() {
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
                self.headers
                    .extend(crate::sync::ncsp::window_codec::decode_header_columns(
                        raw, parent,
                    )?);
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

    pub(in crate::sync::ncsp) fn ledger_count(&self) -> usize {
        self.historical.len() + self.window_txs.len() + self.stubs.len()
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
        let mut blocks = Vec::with_capacity(self.headers.len());
        for (header, hashes) in std::mem::take(&mut self.headers) {
            let mut txs = Vec::with_capacity(hashes.len());
            let mut vm_states = Vec::with_capacity(hashes.len());
            for hash in &hashes {
                let record = by_hash.remove(hash).ok_or_else(|| {
                    anyhow::anyhow!("NCSP v3 window is missing transaction {hash}")
                })?;
                if record.height != header.index() {
                    bail!(
                        "NCSP v3 transaction {hash} height {} does not match block {}",
                        record.height,
                        header.index()
                    );
                }
                txs.push(crate::sync::ncsp::window_codec::transaction_from_unsigned(
                    &record.unsigned,
                    hash,
                )?);
                vm_states.push(record.vm_state);
            }
            blocks.push((Block::from_parts(header, txs), vm_states));
        }
        if !by_hash.is_empty() {
            bail!("NCSP v3 window transactions are not referenced by any header");
        }
        Ok(blocks)
    }
}
