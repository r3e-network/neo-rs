//! Negative evidence only. A shared height cannot show which trackers ran.
//! Record the last block each index is known to have skipped. No record is
//! also valid for legacy writers and must never be treated as proof of coverage.

use super::{TokensTrackerSettings, TrackerCheckpoint};
use neo_storage::persistence::StoreSnapshot;

// Exact, versioned key. Older heights, bindings and NCSP hints stay readable.
pub(super) const KEY: &[u8] = b"\xfeTCAP\x01";
const NAMES: [&str; 4] = [
    "NEP-17 balances",
    "NEP-11 balances",
    "NEP-17 history",
    "NEP-11 history",
];

#[derive(Clone, Copy)]
pub(super) struct Indexes {
    enabled: [bool; 4],
    // Only a live DB inspected before its very first write can establish
    // this. A replay worker always has an empty, range-local delta store.
    pub(super) started_empty: bool,
}

impl Indexes {
    pub(super) fn new(nep17: bool, nep11: bool, history: bool) -> Self {
        Self {
            enabled: [nep17, nep11, nep17 && history, nep11 && history],
            started_empty: false,
        }
    }

    pub(super) fn configured(settings: &TokensTrackerSettings) -> Self {
        Self::new(
            settings.enabled_nep17(),
            settings.enabled_nep11(),
            settings.track_history,
        )
    }
}

/// Whole batches can advance by more than one block. Only a known start
/// permits inferring a gap from the distance to the previous shared cursor.
#[derive(Clone, Copy)]
pub(super) enum IndexUpdate {
    Blocks {
        indexes: Indexes,
        first: Option<u32>,
        skipped_through: Option<u32>,
    },
    /// A final NCSP cutoff may bind the height that staged the native rows.
    /// The snapshot is a balance seed, not an execution of pre-cutoff history.
    Cutoff(Indexes),
}

impl IndexUpdate {
    pub(super) fn record(
        self,
        snapshot: &mut dyn StoreSnapshot,
        network: u32,
        previous: Option<TrackerCheckpoint>,
        height: u32,
    ) -> Result<(), String> {
        let (enabled, gap) = match self {
            Self::Blocks {
                indexes,
                first,
                skipped_through,
            } => {
                if previous.is_some_and(|old| old.height >= height) {
                    return Ok(());
                }
                let between = first
                    .and_then(|start| start.checked_sub(1))
                    .filter(|end| previous.map_or(indexes.started_empty, |old| old.height < *end));
                // A replay can overlap a previously committed prefix. Its
                // omitted blocks at or below that tip are not new omissions.
                let within =
                    skipped_through.filter(|end| previous.is_none_or(|old| old.height < *end));
                (indexes.enabled, between.max(within))
            }
            Self::Cutoff(indexes) => {
                let [nep17, nep11, _, _] = indexes.enabled;
                ([nep17, nep11, true, true], None)
            }
        };
        if gap.is_none() && enabled.iter().all(|&active| active) {
            return Ok(());
        }

        let mut skipped = load(snapshot, network, previous)?;
        let mut bytes = Vec::with_capacity(4 + 8 * NAMES.len());
        bytes.extend_from_slice(&network.to_be_bytes());
        for (last, active) in skipped.iter_mut().zip(enabled) {
            *last = (*last).max(if active { gap } else { Some(height) });
            // u64(height) + 1 distinguishes genesis from an unknown slot.
            bytes.extend_from_slice(&last.map_or(0, |h| u64::from(h) + 1).to_be_bytes());
        }
        snapshot
            .put(KEY.to_vec(), bytes)
            .map_err(|err| format!("cannot record skipped token indexes: {err}"))
    }
}

fn load(
    snapshot: &dyn StoreSnapshot,
    network: u32,
    tip: Option<TrackerCheckpoint>,
) -> Result<[Option<u32>; 4], String> {
    // A legacy writer can advance the cursor after an interrupted first
    // commit without accounting for the missing prefix.
    if tip.is_some() && snapshot.has_record_bytes(super::checkpoint::UNFINISHED_START_KEY) {
        return Err("TokensTracker has a cursor with an unfinished index start".into());
    }
    let Some(bytes) = snapshot.try_get_bytes(KEY) else {
        return Ok([None; 4]);
    };
    let Some(tip) = tip else {
        return Err("TokensTracker has skipped indexes without a checkpoint".into());
    };
    if bytes.len() != 4 + 8 * NAMES.len() || bytes[..4] != network.to_be_bytes() {
        return Err("invalid TokensTracker skipped-index record or network".into());
    }
    let mut skipped = [None; 4];
    for (slot, &raw) in skipped.iter_mut().zip(bytes[4..].as_chunks::<8>().0) {
        let encoded = u64::from_be_bytes(raw);
        if encoded > u64::from(tip.height) + 1 {
            return Err("TokensTracker skipped-index record exceeds the committed height".into());
        }
        *slot = encoded.checked_sub(1).map(|h| h as u32);
    }
    Ok(skipped)
}

pub(super) fn check_required(
    snapshot: &dyn StoreSnapshot,
    settings: &TokensTrackerSettings,
    tip: Option<TrackerCheckpoint>,
) -> Result<(), String> {
    let skipped = load(snapshot, settings.network, tip)?;
    let history_cutoff = settings
        .retention_blocks
        .filter(|&n| n != 0)
        .and_then(|n| tip?.height.checked_sub(n));
    for (i, (required, skipped)) in Indexes::configured(settings)
        .enabled
        .into_iter()
        .zip(skipped)
        .enumerate()
    {
        if let Some(height) = skipped
            && required
            && !(i >= 2 && history_cutoff.is_some_and(|cutoff| height <= cutoff))
        {
            return Err(format!(
                "TokensTracker skipped {} at height {height}. Restore matching indexes or replay into fresh storage with the required trackers enabled",
                NAMES[i]
            ));
        }
    }
    Ok(())
}

/// A batch reconciliation can also run on nodes without a strict startup
/// role. Tell those callers why they cannot rely on missing balance rows.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum Nep17BalanceGap {
    Skipped { height: u32 },
    InvalidRecord,
}

impl Nep17BalanceGap {
    pub(crate) fn read(
        snapshot: &dyn StoreSnapshot,
        network: u32,
        tip: Option<TrackerCheckpoint>,
    ) -> Option<Self> {
        match load(snapshot, network, tip) {
            Ok([height, _, _, _]) => height.map(|height| Self::Skipped { height }),
            Err(_) => Some(Self::InvalidRecord),
        }
    }
}

#[cfg(test)]
mod tests;
