//! Helper extensions for TokensTracker.
//!
//! Utility functions for serialization size calculation and database queries.

use crate::rpc_error::RpcError;
use neo_primitives::codec::serializable::helper::get_var_size_bytes;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_storage::persistence::{SeekDirection, Store};
use num_bigint::BigInt;

/// Records the scanner may read per accepted result.
///
/// Callers filter raw tracker rows after they are read (unknown contracts,
/// missing metadata), so a small surplus of reads is required to fill a page.
/// Without a cap a filter that discards most rows would still walk the whole
/// keyspace.
pub const SCAN_LIMIT_MULTIPLIER: usize = 10;

/// Upper bound on rows read while collecting at most `max_results` matches.
#[must_use]
pub fn scan_limit(max_results: usize) -> usize {
    max_results
        .saturating_mul(SCAN_LIMIT_MULTIPLIER)
        .max(max_results)
}

/// Returns the Neo var-size contribution of a BigInt.
pub fn bigint_var_size(value: &BigInt) -> usize {
    let bytes = value.to_signed_bytes_le();
    get_var_size_bytes(&bytes)
}

/// Finds entries whose keys start with the given prefix, stopping as soon as
/// `max_results` entries are collected or [`scan_limit`] records have been read.
pub fn find_prefix<TKey, TValue>(
    db: &dyn Store,
    prefix: &[u8],
    max_results: usize,
) -> Result<Vec<(TKey, TValue)>, RpcError>
where
    TKey: Serializable,
    TValue: Serializable,
{
    find_prefix_with_limits(db, prefix, max_results, scan_limit(max_results))
}

/// `find_prefix` with an explicit scan budget.
pub fn find_prefix_with_limits<TKey, TValue>(
    db: &dyn Store,
    prefix: &[u8],
    max_results: usize,
    max_scan_count: usize,
) -> Result<Vec<(TKey, TValue)>, RpcError>
where
    TKey: Serializable,
    TValue: Serializable,
{
    if max_results == 0 || max_scan_count == 0 {
        return Ok(Vec::new());
    }

    let prefix_vec = prefix.to_vec();
    let mut results = Vec::with_capacity(max_results.min(64));

    let snapshot = db.snapshot();
    // `scanned` is the number of entries examined before this one.
    for (scanned, (key_bytes, value_bytes)) in snapshot
        .find(Some(&prefix_vec), SeekDirection::Forward)
        .enumerate()
    {
        if !key_bytes.starts_with(prefix)
            || results.len() >= max_results
            || scanned >= max_scan_count
        {
            break;
        }

        let mut key_reader = MemoryReader::new(&key_bytes[1..]);
        let key = TKey::deserialize(&mut key_reader)
            .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;

        let mut value_reader = MemoryReader::new(&value_bytes);
        let value = TValue::deserialize(&mut value_reader)
            .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;

        results.push((key, value));
    }

    Ok(results)
}

/// Finds entries in the inclusive range [start_key, end_key], stopping as soon
/// as `max_results` entries are collected or [`scan_limit`] records have been
/// read (including records discarded by the range bounds).
pub fn find_range<TKey, TValue>(
    db: &dyn Store,
    start_key: &[u8],
    end_key: &[u8],
    max_results: usize,
) -> Result<Vec<(TKey, TValue)>, RpcError>
where
    TKey: Serializable,
    TValue: Serializable,
{
    find_range_with_limits(db, start_key, end_key, max_results, scan_limit(max_results))
}

/// `find_range` with an explicit scan budget.
pub fn find_range_with_limits<TKey, TValue>(
    db: &dyn Store,
    start_key: &[u8],
    end_key: &[u8],
    max_results: usize,
    max_scan_count: usize,
) -> Result<Vec<(TKey, TValue)>, RpcError>
where
    TKey: Serializable,
    TValue: Serializable,
{
    if max_results == 0 || max_scan_count == 0 {
        return Ok(Vec::new());
    }

    let mut results = Vec::with_capacity(max_results.min(64));

    // `find` only exposes prefix semantics: it returns keys that start with
    // the given prefix. Scanning from `start_key` itself (a full lower-bound
    // key that embeds a timestamp) would return nothing unless some record
    // starts with those exact bytes. The former store implementation leaked a
    // superset for forward seeks (every key >= start_key), which this helper
    // silently relied on to emulate a range scan; with correct prefix
    // semantics we derive the longest common prefix of both bounds instead,
    // so the scan covers every record that can fall inside the range, then
    // filter by the bounds explicitly.
    let common_len = start_key
        .iter()
        .zip(end_key.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let scan_prefix = start_key[..common_len].to_vec();
    let end_prefix = end_key.to_vec();

    let snapshot = db.snapshot();
    // `scanned` is the number of entries examined before this one, whether
    // or not they fell inside the range. Use bounded backward seek so entries
    // strictly past `end_key` are skipped in O(log N) by the store.
    for (scanned, (key_bytes, value_bytes)) in snapshot
        .find_backward_from(Some(&scan_prefix), &end_prefix)
        .enumerate()
    {
        if key_bytes.as_slice() < start_key
            || results.len() >= max_results
            || scanned >= max_scan_count
        {
            break;
        }
        if !key_bytes.starts_with(end_key) && key_bytes.as_slice() > end_key {
            continue;
        }

        let mut key_reader = MemoryReader::new(&key_bytes[1..]);
        let key = TKey::deserialize(&mut key_reader)
            .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;

        let mut value_reader = MemoryReader::new(&value_bytes);
        let value = TValue::deserialize(&mut value_reader)
            .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;

        results.push((key, value));
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::{UInt160, UInt256};
    use neo_storage::persistence::providers::MemoryStore;
    use neo_storage::persistence::write_store::WriteStore;

    // `Serializable` is only implemented for neo primitives, so the tests key
    // records by a 32-byte hash with the ordering index in its leading bytes.
    fn key(prefix: u8, index: u32) -> Vec<u8> {
        let mut bytes = vec![prefix];
        let mut hash = [0u8; 32];
        hash[..4].copy_from_slice(&index.to_be_bytes());
        bytes.extend_from_slice(&hash);
        bytes
    }

    fn seeded_store(count: u32) -> MemoryStore {
        let mut store = MemoryStore::new();
        for index in 0..count {
            store
                .put(key(0x01, index), vec![index as u8; 20])
                .expect("seed record");
        }
        store
    }

    #[test]
    fn find_prefix_stops_once_max_results_is_reached() {
        let store = seeded_store(50);
        let found =
            find_prefix::<UInt256, UInt160>(&store as &dyn Store, &[0x01], 5).expect("prefix scan");
        assert_eq!(found.len(), 5);
    }

    #[test]
    fn find_prefix_honours_scan_limit() {
        let store = seeded_store(50);
        // The page is not filled before the scan cap is hit, so the cap (not
        // max_results) must end the scan.
        let found =
            find_prefix_with_limits::<UInt256, UInt160>(&store as &dyn Store, &[0x01], 50, 3)
                .expect("prefix scan");
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn find_range_stops_once_max_results_is_reached() {
        let store = seeded_store(50);
        let found =
            find_range::<UInt256, UInt160>(&store as &dyn Store, &key(0x01, 0), &key(0x01, 49), 4)
                .expect("range scan");
        assert_eq!(found.len(), 4);
    }

    #[test]
    fn find_range_counts_skipped_entries_against_scan_limit() {
        // Bounded reverse seek starts at `end_key` (39) rather than reading
        // every newer entry (40..=499) and exhausting `max_scan_count`.
        let store = seeded_store(500);
        let found = find_range_with_limits::<UInt256, UInt160>(
            &store as &dyn Store,
            &key(0x01, 0),
            &key(0x01, 39),
            50,
            5,
        )
        .expect("range scan");
        assert_eq!(found.len(), 5);
        assert_eq!(found[0].1.to_bytes()[0], 39);
        assert_eq!(found[1].1.to_bytes()[0], 38);
        assert_eq!(found[2].1.to_bytes()[0], 37);
        assert_eq!(found[3].1.to_bytes()[0], 36);
        assert_eq!(found[4].1.to_bytes()[0], 35);
    }

    #[test]
    fn find_range_returns_descending_and_includes_end_prefix_extensions() {
        let mut store = MemoryStore::new();
        for index in [10u32, 20, 21, 30] {
            store
                .put(key(0x01, index), vec![index as u8; 20])
                .expect("seed record");
        }
        // An end_key prefix covering [0x01, 0, 0, 0, 20] is shorter than full
        // 33-byte keys, so keys starting with that prefix (index 20) compare
        // lexicographically greater than `end_key` yet must be included.
        let end_prefix = vec![0x01, 0, 0, 0, 20];
        let found = find_range_with_limits::<UInt256, UInt160>(
            &store as &dyn Store,
            &key(0x01, 10),
            &end_prefix,
            50,
            50,
        )
        .expect("range scan with short end prefix");
        let seen: Vec<u8> = found.iter().map(|(_, v)| v.to_bytes()[0]).collect();
        assert_eq!(seen, vec![20, 10]);
    }
}
