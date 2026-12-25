//! Compact ledger hash-only records and conflict stubs.

use super::constants::{HASH_KEY_SUFFIX, LEDGER_ID, PREFIX_TRANSACTION, STUB_KEY_SUFFIX};
use anyhow::{Result, bail};
use neo_execution::LedgerContract;
use neo_primitives::{UInt160, UInt256};
use neo_storage::StorageKey;
use neo_storage::persistence::{SeekDirection, StoreCache};

pub(in crate::sync::ncsp) fn collect_compact_ledger(
    cache: &StoreCache,
    window_start: u32,
) -> Result<(
    Vec<crate::sync::ncsp::window_codec::HistoricalHash>,
    Vec<crate::sync::ncsp::window_codec::ConflictStub>,
)> {
    let ledger = LedgerContract::new();
    let prefix = StorageKey::create(LEDGER_ID, PREFIX_TRANSACTION);
    let mut historical = Vec::new();
    let mut stubs = Vec::new();
    for (key, item) in cache.find(Some(&prefix), SeekDirection::Forward) {
        if key.id != LEDGER_ID || key.suffix().first().copied() != Some(PREFIX_TRANSACTION) {
            break;
        }
        let suffix = key.suffix();
        if suffix.len() == HASH_KEY_SUFFIX {
            let hash = UInt256::from_bytes(&suffix[1..])
                .map_err(|e| anyhow::anyhow!("ledger transaction hash: {e}"))?;
            if let Some(state) = ledger
                .get_transaction_state(cache, &hash)
                .map_err(|e| anyhow::anyhow!("read transaction state: {e}"))?
            {
                let height = state.block_index();
                if height != 0 && height < window_start {
                    historical
                        .push(crate::sync::ncsp::window_codec::HistoricalHash { hash, height });
                }
            }
        } else if suffix.len() == STUB_KEY_SUFFIX {
            let hash = UInt256::from_bytes(&suffix[1..33])
                .map_err(|e| anyhow::anyhow!("conflict hash: {e}"))?;
            let signer = UInt160::from_bytes(&suffix[33..])
                .map_err(|e| anyhow::anyhow!("conflict signer: {e}"))?;
            let height = stub_height(&item.value_bytes())?;
            if height >= window_start {
                stubs.push(crate::sync::ncsp::window_codec::ConflictStub {
                    hash,
                    signer,
                    height,
                });
            }
        }
    }
    historical.sort_by_key(|a| a.hash);
    Ok((historical, stubs))
}

pub(super) fn stub_height(bytes: &[u8]) -> Result<u32> {
    if bytes.first().copied() == Some(0x02) && bytes.len() >= 5 {
        return Ok(u32::from_le_bytes(bytes[1..5].try_into().unwrap()));
    }
    if bytes.first().copied() == Some(0x41) && bytes.get(1).copied() == Some(1) {
        let mut pos = 2usize;
        if bytes.get(pos).copied() != Some(0x21) {
            bail!("conflict stub is missing the block-index integer");
        }
        pos += 1;
        let len = *bytes
            .get(pos)
            .ok_or_else(|| anyhow::anyhow!("truncated conflict stub"))? as usize;
        pos += 1;
        let raw = bytes
            .get(pos..pos + len)
            .ok_or_else(|| anyhow::anyhow!("truncated conflict stub integer"))?;
        let mut buf = [0u8; 4];
        let copy = raw.len().min(4);
        buf[..copy].copy_from_slice(&raw[..copy]);
        return Ok(u32::from_le_bytes(buf));
    }
    bail!("unrecognized conflict stub encoding")
}

pub(super) fn conflict_stub_bytes(height: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(0x41);
    out.push(0x01);
    out.push(0x21);
    if height == 0 {
        out.push(0);
        return out;
    }
    let raw = height.to_le_bytes();
    let sig_len = 4 - (height.leading_zeros() as usize / 8);
    let need_sign_pad = (raw[sig_len - 1] & 0x80) != 0;
    out.push((sig_len + usize::from(need_sign_pad)) as u8);
    out.extend_from_slice(&raw[..sig_len]);
    if need_sign_pad {
        out.push(0);
    }
    out
}
