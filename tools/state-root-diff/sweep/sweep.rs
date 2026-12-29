//! Forward comparison of the local state-root records against the reference.
//!
//! Both sides are consumed in ascending height order:
//! * local records come from one bounded forward prefix iterator over the
//!   state-root namespace, which sorts numerically by height, so 13.1M heights
//!   cost one sequential scan instead of 13.1M point reads;
//! * reference hashes come from the disk-backed height index built in the first
//!   pass, so unordered reference rows still compare in order.
//!
//! Nothing here can write to the database: the caller hands in a `DB` that was
//! opened read-only (or as a secondary), and this module only calls
//! `get`/`iterator_opt`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use neo_primitives::UInt256;
use neo_storage::persistence::{ReadOnlyStore, SeekDirection, Store, StoreCache};
use neo_storage::types::StorageKey;
use neo_system::state_service::record_schema;
use std::sync::Arc;

use super::reference_index::{HASH_LEN, HeightHashIndex};

/// Heights to compare plus the mismatch policy.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SweepConfig {
    /// First height compared (inclusive).
    pub start: u32,
    /// Last height compared (inclusive).
    pub end: u32,
    /// Stop at the first hash mismatch instead of collecting every mismatch.
    pub stop_on_first_mismatch: bool,
}

/// First differing height, with both hashes in canonical display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mismatch {
    /// Height that differs.
    pub height: u32,
    /// Hash persisted in the local database.
    pub local: [u8; HASH_LEN],
    /// Hash stated by the reference file.
    pub reference: [u8; HASH_LEN],
}

impl Mismatch {
    /// Local hash as a `0x`-prefixed display string.
    #[must_use]
    pub(crate) fn local_hex(&self) -> String {
        UInt256::from(self.local).to_string()
    }

    /// Reference hash as a `0x`-prefixed display string.
    #[must_use]
    pub(crate) fn reference_hex(&self) -> String {
        UInt256::from(self.reference).to_string()
    }
}

/// Per-height observation used for progress reporting.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Observation {
    /// Height just processed.
    pub height: u32,
    /// Heights accounted for so far, relative to `start`.
    pub processed: u64,
    /// Cumulative compared heights whose hashes are equal.
    pub matches: u64,
    /// Cumulative compared heights whose hashes differ.
    pub mismatches: u64,
    /// Cumulative requested heights with no local root record.
    pub missing_local: u64,
    /// Cumulative requested heights with no reference row.
    pub missing_reference: u64,
    /// Cumulative undecodable local records.
    pub decode_errors: u64,
}

/// Everything the JSON result and the exit code are derived from.
#[derive(Debug, Clone, Default)]
pub(crate) struct SweepOutcome {
    /// Heights present on both sides and therefore actually compared.
    pub compared: u64,
    /// Compared heights whose hashes are equal.
    pub matches: u64,
    /// Compared heights whose hashes differ.
    pub mismatches: u64,
    /// Requested heights with no local root record.
    pub missing_local: u64,
    /// Requested heights with no reference row.
    pub missing_reference: u64,
    /// Local records whose bytes are not a decodable state-root record.
    pub decode_errors: u64,
    /// Lowest local height seen inside the requested range.
    pub first_local_height: Option<u32>,
    /// Highest local height seen inside the requested range.
    pub last_local_height: Option<u32>,
    /// First mismatch, if any.
    pub first_mismatch: Option<Mismatch>,
    /// Lowest requested height without a local record.
    pub first_missing_local: Option<u32>,
    /// Lowest requested height without a reference row.
    pub first_missing_reference: Option<u32>,
    /// Whether the sweep reached `end` without stopping early.
    pub sweep_complete: bool,
    /// Wall time spent in the comparison pass.
    pub elapsed: Duration,
}

impl SweepOutcome {
    /// True only when every requested height was compared and matched.
    #[must_use]
    pub(crate) fn is_clean(&self) -> bool {
        self.sweep_complete
            && self.mismatches == 0
            && self.decode_errors == 0
            && self.missing_local == 0
            && self.missing_reference == 0
            && self.compared > 0
    }
}

/// Streams local records in `[start, end]` and compares them with the index.
///
/// `observe` is called once per accounted height so callers can print windowed
/// and cumulative rates without the sweep owning a clock.
pub(crate) fn sweep(
    db: &Arc<dyn Store>,
    index: &mut HeightHashIndex,
    config: &SweepConfig,
    mut observe: impl FnMut(Observation),
) -> Result<SweepOutcome> {
    let started = Instant::now();
    let prefix = record_schema::state_root_record_prefix();
    let mut lower = prefix.clone();
    lower.extend_from_slice(&config.start.to_be_bytes());
    let mut upper = prefix.clone();
    upper.extend_from_slice(&config.end.to_be_bytes());

    let prefix_key = StorageKey::from_bytes(&prefix);
    let cache = StoreCache::new_from_snapshot(db.snapshot());
    let mut outcome = SweepOutcome::default();
    let mut expected_next = u64::from(config.start);
    let mut stopped_early = false;
    let mut reached_end = false;
    let mut cursor: Option<StorageKey> = config.start.checked_sub(1).map(|prev| {
        let mut key = prefix.clone();
        key.extend_from_slice(&prev.to_be_bytes());
        StorageKey::from_bytes(&key)
    });

    loop {
        let rows = cache.seek_limited(
            Some(&prefix_key),
            cursor.as_ref(),
            SeekDirection::Forward,
            4_096,
        );
        if rows.is_empty() {
            break;
        }
        let batch_len = rows.len();
        for (sk, item) in rows {
            let key = sk.to_array();
            let value = item.value();
            if !key.starts_with(&prefix) {
                reached_end = true;
                break;
            }
            cursor = Some(sk.clone());
            if config.start > 0 && key.as_slice() < lower.as_slice() {
                continue;
            }
            if key.as_slice() > upper.as_slice() {
                reached_end = true;
                break;
            }
            if key.len() != prefix.len() + 4 {
                outcome.decode_errors += 1;
                continue;
            }
            let mut raw_height = [0u8; 4];
            raw_height.copy_from_slice(&key[prefix.len()..]);
            let height = u32::from_be_bytes(raw_height);
            if height < config.start {
                continue;
            }
            if height > config.end {
                reached_end = true;
                break;
            }
            let height64 = u64::from(height);
            if height64 > expected_next {
                account_gap(
                    index,
                    &mut outcome,
                    expected_next,
                    height64,
                    &mut observe,
                    config,
                )?;
            }

            outcome.first_local_height.get_or_insert(height);
            outcome.last_local_height = Some(height);

            // Decode with the canonical live-service decoder: a record this tool
            // cannot decode is a decode failure, never a silent hash comparison.
            match record_schema::decode_state_root_record(height, value) {
                None => outcome.decode_errors += 1,
                Some(root) => {
                    let local = root.root_hash.to_array();
                    match index
                        .get(height)
                        .with_context(|| format!("failed to look up reference height {height}"))?
                    {
                        None => {
                            outcome.missing_reference += 1;
                            outcome.first_missing_reference.get_or_insert(height);
                        }
                        Some(reference) => {
                            outcome.compared += 1;
                            if reference == local {
                                outcome.matches += 1;
                            } else {
                                outcome.mismatches += 1;
                                outcome.first_mismatch.get_or_insert(Mismatch {
                                    height,
                                    local,
                                    reference,
                                });
                                if config.stop_on_first_mismatch {
                                    stopped_early = true;
                                }
                            }
                        }
                    }
                }
            }

            expected_next = height64 + 1;
            observe(Observation {
                height,
                processed: expected_next - u64::from(config.start),
                matches: outcome.matches,
                mismatches: outcome.mismatches,
                missing_local: outcome.missing_local,
                missing_reference: outcome.missing_reference,
                decode_errors: outcome.decode_errors,
            });
            if stopped_early {
                break;
            }
            if height == config.end {
                reached_end = true;
                break;
            }
        }
        if stopped_early || reached_end || batch_len < 4_096 {
            break;
        }
    }

    if !stopped_early && expected_next <= u64::from(config.end) {
        account_gap(
            index,
            &mut outcome,
            expected_next,
            u64::from(config.end) + 1,
            &mut observe,
            config,
        )?;
    }

    outcome.sweep_complete = !stopped_early;
    outcome.elapsed = started.elapsed();
    Ok(outcome)
}

/// Accounts for requested heights in `[from, to)` that have no local record.
fn account_gap(
    index: &mut HeightHashIndex,
    outcome: &mut SweepOutcome,
    from: u64,
    to: u64,
    observe: &mut impl FnMut(Observation),
    config: &SweepConfig,
) -> Result<()> {
    let checked_end = index.stats().max_height.map_or(from, |max| {
        u64::from(max).saturating_add(1).min(to).max(from)
    });
    let mut height = from;
    while height < checked_end {
        let height32 = u32::try_from(height).context("height exceeds u32")?;
        outcome.missing_local += 1;
        outcome.first_missing_local.get_or_insert(height32);
        if index
            .get(height32)
            .with_context(|| format!("failed to look up reference height {height32}"))?
            .is_none()
        {
            outcome.missing_reference += 1;
            outcome.first_missing_reference.get_or_insert(height32);
        }
        observe(Observation {
            height: height32,
            processed: height + 1 - u64::from(config.start),
            matches: outcome.matches,
            mismatches: outcome.mismatches,
            missing_local: outcome.missing_local,
            missing_reference: outcome.missing_reference,
            decode_errors: outcome.decode_errors,
        });
        height += 1;
    }
    if checked_end < to {
        let tail_count = to - checked_end;
        let first_tail = u32::try_from(checked_end).context("height exceeds u32")?;
        let last_tail = u32::try_from(to - 1).context("height exceeds u32")?;
        outcome.missing_local += tail_count;
        outcome.first_missing_local.get_or_insert(first_tail);
        outcome.missing_reference += tail_count;
        outcome.first_missing_reference.get_or_insert(first_tail);
        observe(Observation {
            height: last_tail,
            processed: to - u64::from(config.start),
            matches: outcome.matches,
            mismatches: outcome.mismatches,
            missing_local: outcome.missing_local,
            missing_reference: outcome.missing_reference,
            decode_errors: outcome.decode_errors,
        });
    }
    Ok(())
}

/// Reads the durable local/validated cursors from an opened database.
pub(crate) fn read_cursors(db: &Arc<dyn Store>) -> Result<(Option<u32>, Option<u32>)> {
    let local = read_cursor(db, &record_schema::local_root_cursor_key().to_array())?;
    let validated = read_cursor(db, &record_schema::validated_root_cursor_key().to_array())?;
    Ok((local, validated))
}

fn read_cursor(db: &Arc<dyn Store>, key: &[u8]) -> Result<Option<u32>> {
    let sk = StorageKey::from_bytes(key);
    let Some(item) = db.try_get(&sk) else {
        return Ok(None);
    };
    Ok(record_schema::decode_cursor(item.value()))
}
