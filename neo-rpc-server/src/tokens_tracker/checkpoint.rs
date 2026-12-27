//! Durable progress shared by all enabled token standards.
//!
//! Keep the four-byte height readable by older nodes. The optional second
//! record repeats that height so a downgraded writer cannot accidentally pair
//! a new height with an old block. Network magic is outside the N3 block hash.

use super::coverage::{self, IndexUpdate};
use neo_primitives::UInt256;
use neo_storage::persistence::{SeekDirection, StoreSnapshot};

const HEIGHT_KEY: [u8; 1] = [0xfc];
const BINDING_KEY: [u8; 1] = [0xfd];
// Keep the original two records readable by older nodes. A versioned key
// avoids assigning meaning to unrelated historical 0xfe rows.
const NCSP_SEED_KEY: &[u8] = b"\xfeNCSP\x01";
// A sibling tracker can commit rows before the first shared checkpoint.
// Preserve the original empty-store observation across that interval.
pub(super) const UNFINISHED_START_KEY: &[u8] = b"\xfeTSTART\x01";

fn encode_binding(network: u32, height: u32, hash: UInt256) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + UInt256::LENGTH);
    bytes.extend_from_slice(&network.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(hash.as_byte_slice());
    bytes
}

fn decode_binding(bytes: &[u8]) -> Result<(u32, u32, UInt256), String> {
    let (network, rest) = bytes
        .split_first_chunk::<4>()
        .ok_or("invalid TokensTracker network")?;
    let (height, hash) = rest
        .split_first_chunk::<4>()
        .ok_or("invalid TokensTracker binding height")?;
    let hash = UInt256::from_bytes(hash).map_err(|_| "invalid TokensTracker binding hash")?;
    Ok((
        u32::from_be_bytes(*network),
        u32::from_be_bytes(*height),
        hash,
    ))
}

/// Immutable NCSP import facts. Neither the input count nor the verified row
/// count can establish that every holder was supplied by the exporter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NcspBalanceSeed {
    pub network: u32,
    pub cutoff_height: u32,
    pub cutoff_hash: UInt256,
    pub holder_hints: u64,
    pub nep17_verified_rows: u64,
}

impl NcspBalanceSeed {
    fn is_valid(&self) -> bool {
        // NCSP v3 manifests reject zero cutoffs and more than 50M hints
        // (neo-node/src/sync/ncsp/format/manifest_v3.rs).
        self.cutoff_height != 0
            && self.holder_hints <= 50_000_000
            && self.nep17_verified_rows <= self.holder_hints
    }

    pub(crate) fn load(snapshot: &dyn StoreSnapshot) -> Option<Self> {
        let bytes = snapshot.try_get_bytes(NCSP_SEED_KEY)?;
        let (binding, counts) = bytes.split_first_chunk::<{ 8 + UInt256::LENGTH }>()?;
        let (network, cutoff_height, cutoff_hash) = decode_binding(binding).ok()?;
        let (hints, verified) = counts.split_first_chunk::<8>()?;
        let holder_hints = u64::from_be_bytes(*hints);
        let nep17_verified_rows = u64::from_be_bytes(verified.try_into().ok()?);
        let seed = Self {
            network,
            cutoff_height,
            cutoff_hash,
            holder_hints,
            nep17_verified_rows,
        };
        seed.is_valid().then_some(seed)
    }

    pub(super) fn write(&self, snapshot: &mut dyn StoreSnapshot) -> Result<(), String> {
        if !self.is_valid() {
            return Err("invalid NCSP token balance seed".to_owned());
        }
        let mut bytes = encode_binding(self.network, self.cutoff_height, self.cutoff_hash);
        bytes.extend_from_slice(&self.holder_hints.to_be_bytes());
        bytes.extend_from_slice(&self.nep17_verified_rows.to_be_bytes());
        snapshot
            .put(NCSP_SEED_KEY.to_vec(), bytes)
            .map_err(|err| format!("tokens tracker NCSP seed put failed: {err}"))
    }

    pub(super) fn clear(snapshot: &mut dyn StoreSnapshot) -> Result<(), String> {
        if snapshot.has_record_bytes(NCSP_SEED_KEY) {
            snapshot
                .delete(NCSP_SEED_KEY.to_vec())
                .map_err(|err| format!("tokens tracker NCSP seed delete failed: {err}"))?;
        }
        Ok(())
    }
}

/// Last completed token index commit. A legacy cursor has only a height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackerCheckpoint {
    /// Height committed by the final enabled tracker.
    pub height: u32,
    /// Network magic and block hash recorded with this height, if known.
    pub binding: Option<(u32, UInt256)>,
}

impl TrackerCheckpoint {
    /// Checks the recorded tip only. This cannot prove historical coverage.
    #[must_use]
    pub fn verifies(&self, network: u32, height: u32, hash: UInt256) -> bool {
        self.height == height && self.binding == Some((network, hash))
    }

    pub(super) fn is_reserved_key(key: &[u8]) -> bool {
        key == HEIGHT_KEY
            || key == BINDING_KEY
            || key == NCSP_SEED_KEY
            || key == UNFINISHED_START_KEY
            || key == coverage::KEY
    }

    /// Before the first shared cursor, only a nonempty partial write needs a
    /// marker. An empty store must remain eligible for genesis recovery.
    pub(super) fn preserve_empty_start(
        snapshot: &mut dyn StoreSnapshot,
        network: u32,
    ) -> Result<(), String> {
        if !snapshot.has_record_bytes(&HEIGHT_KEY)
            && !snapshot
                .seek_limited_bytes(None, None, SeekDirection::Forward, 1)
                .is_empty()
        {
            snapshot
                .put(
                    UNFINISHED_START_KEY.to_vec(),
                    network.to_be_bytes().to_vec(),
                )
                .map_err(|err| format!("cannot preserve unfinished token index start: {err}"))?;
        }
        Ok(())
    }

    pub(super) fn load_height(snapshot: &dyn StoreSnapshot) -> Result<Option<u32>, String> {
        snapshot
            .try_get_bytes(&HEIGHT_KEY)
            .map(|bytes| {
                bytes
                    .as_slice()
                    .try_into()
                    .map(u32::from_be_bytes)
                    .map_err(|_| "invalid TokensTracker height record".to_owned())
            })
            .transpose()
    }

    /// Read both keys from the same snapshot as the balances. Corruption
    /// must remain distinguishable from a store predating the binding.
    pub(crate) fn load(snapshot: &dyn StoreSnapshot) -> Result<Option<Self>, String> {
        let height = Self::load_height(snapshot)?;
        let binding = match snapshot.try_get_bytes(&BINDING_KEY) {
            None => None,
            Some(bytes) => {
                let (network, recorded_height, hash) = decode_binding(&bytes)?;
                if Some(recorded_height) != height {
                    return Err("TokensTracker binding and height disagree".to_owned());
                }
                Some((network, hash))
            }
        };
        Ok(height.map(|height| Self { height, binding }))
    }

    /// Legacy writers can change balances without naming their source block.
    pub(super) fn remove_binding(&self, snapshot: &mut dyn StoreSnapshot) -> Result<(), String> {
        if self.binding.is_some() {
            snapshot
                .delete(BINDING_KEY.to_vec())
                .map_err(|err| format!("tokens tracker binding delete failed: {err}"))?;
        }
        NcspBalanceSeed::clear(snapshot)
    }

    /// Stage the cursor in the transaction that publishes the final rows.
    /// NCSP can first seed native balances and then bind the verified cutoff
    /// at the same height, including when there are no holder hints.
    pub(super) fn write(
        snapshot: &mut dyn StoreSnapshot,
        network: u32,
        height: u32,
        hash: Option<UInt256>,
        rows_changed: bool,
        mut update: Option<IndexUpdate>,
    ) -> Result<(), String> {
        let current = Self::load(snapshot)?;
        if current.is_none() {
            let interrupted = snapshot.try_get_bytes(UNFINISHED_START_KEY);
            if interrupted
                .as_deref()
                .is_some_and(|bytes| bytes != network.to_be_bytes())
            {
                return Err("invalid unfinished token index start or network".into());
            }
            let mut clear_start = interrupted.is_some();
            if let Some(IndexUpdate::Blocks { indexes, .. }) = &mut update {
                indexes.started_empty |= clear_start;
                clear_start = indexes.started_empty;
            }
            // Both trackers opened snapshots before either committed. The
            // publisher must delete a sibling's marker even if it cannot see it.
            if clear_start {
                snapshot
                    .delete(UNFINISHED_START_KEY.to_vec())
                    .map_err(|err| format!("cannot finish token index start: {err}"))?;
            }
        }
        if let Some(old) = current
            && old.height > height
        {
            // Preserve monotonic progress, but a historical overlay that
            // changes balances cannot retain a newer block's attestation.
            if rows_changed {
                old.remove_binding(snapshot)?;
            }
            return Ok(());
        }
        if let Some(hash) = hash {
            if let Some(old) = current
                && let Some((magic, previous_hash)) = old.binding
                && (magic != network || (old.height == height && previous_hash != hash))
            {
                return Err(
                    "TokensTracker checkpoint conflicts with the block being indexed".into(),
                );
            }
            // Binding a formerly anonymous index cannot certify an old seed.
            if current.is_none_or(|old| old.binding.is_none()) {
                NcspBalanceSeed::clear(snapshot)?;
            }
            snapshot
                .put(BINDING_KEY.to_vec(), encode_binding(network, height, hash))
                .map_err(|err| format!("tokens tracker binding put failed: {err}"))?;
        } else if let Some(old) = current
            && (old.height < height || rows_changed)
        {
            old.remove_binding(snapshot)?;
        }
        if let Some(update) = update {
            update.record(snapshot, network, current, height)?;
        }
        if current.is_none_or(|old| old.height < height) {
            snapshot
                .put(HEIGHT_KEY.to_vec(), height.to_be_bytes().to_vec())
                .map_err(|err| format!("tokens tracker height watermark put failed: {err}"))?;
        }
        Ok(())
    }
}
