use super::*;

fn key(n: u8) -> RwKey {
    RwKey::new(vec![n; 32])
}

fn tracker(reads: &[u8], writes: &[u8]) -> RwSetTracker {
    let mut result = RwSetTracker::new();
    for &read in reads {
        result.record_read(key(read));
    }
    for &write in writes {
        result.record_write(key(write));
    }
    result
}

#[test]
fn records_reads_and_writes_without_duplicates() {
    let mut set = RwSetTracker::new();
    set.record_read(key(1));
    set.record_read(key(1));
    set.record_write(key(2));
    set.record_write(key(2));

    assert_eq!(set.read_set().len(), 1);
    assert_eq!(set.write_set().len(), 1);
    assert_eq!(set.total_accesses(), 4);
    assert!(set.read(&key(1)));
    assert!(set.wrote(&key(2)));
    assert!(set.has_reads() && set.has_writes());
}

#[test]
fn disjoint_sets_do_not_conflict() {
    let a = tracker(&[1, 2], &[3, 4]);
    let b = tracker(&[5, 6], &[7, 8]);

    assert!(!a.has_conflict(&b));
    assert!(!b.has_conflict(&a));
    assert!(!a.conflicts_with(&b));
}

#[test]
fn write_read_conflict_is_directional_for_conflicts_with() {
    let writer = tracker(&[], &[1]);
    let reader = tracker(&[1], &[]);

    assert!(writer.conflicts_with(&reader));
    assert!(!reader.conflicts_with(&writer));
    assert!(reader.has_conflict(&writer));
    assert!(writer.has_conflict(&reader));
}

#[test]
fn write_write_conflict() {
    let a = tracker(&[], &[1]);
    let b = tracker(&[], &[1]);

    assert!(a.has_conflict(&b));
    assert!(a.conflicts_with(&b));
    assert!(b.conflicts_with(&a));
}

#[test]
fn absent_read_conflicts_with_later_creation() {
    let mut reader = RwSetTracker::new();
    reader.record_absent_read(key(9));
    let writer = tracker(&[], &[9]);

    assert!(reader.has_absent_reads());
    assert!(reader.read(&key(9)));
    assert!(writer.conflicts_with(&reader));
    assert!(reader.has_conflict(&writer));

    let unrelated = tracker(&[], &[10]);
    assert!(!reader.has_conflict(&unrelated));
}

#[test]
fn prefix_read_conflicts_with_matching_write_only() {
    let mut scanner = RwSetTracker::new();
    scanner.record_read_prefix(vec![0xAA]);
    scanner.record_read(RwKey::new(vec![0xAA, 0x01]));

    let mut matching = RwSetTracker::new();
    matching.record_write(RwKey::new(vec![0xAA, 0x02]));
    assert!(scanner.has_conflict(&matching));

    let mut non_matching = RwSetTracker::new();
    non_matching.record_write(RwKey::new(vec![0xAB, 0x02]));
    assert!(!scanner.has_conflict(&non_matching));
    assert!(scanner.has_read_prefixes());
}

#[test]
fn prefix_read_of_wide_range_matches_nested_keys() {
    let mut scanner = RwSetTracker::new();
    scanner.record_read_prefix(vec![0x10, 0x20]);

    let mut writer = RwSetTracker::new();
    writer.record_write(RwKey::new(vec![0x10, 0x20, 0x30, 0x40]));

    assert!(scanner.has_conflict(&writer));
    assert!(writer.has_conflict(&scanner));
}

#[test]
fn events_are_not_conflict_keys() {
    let mut a = RwSetTracker::new();
    a.record_notify_event(key(1));
    a.record_log_event(key(1));

    let b = tracker(&[], &[1]);
    assert!(!a.has_conflict(&b));
    assert!(a.has_events());
    assert!(!a.is_empty());
}

#[test]
fn write_versions_increase_and_reads_observe_them() {
    let mut set = RwSetTracker::with_generation(5);
    set.record_write(key(1));
    set.record_read(key(1));

    assert_eq!(set.read_versions().get(&key(1)), Some(&6));
    assert_eq!(set.write_versions().get(&key(1)), Some(&6));
    assert_eq!(set.write_clock(), 6);
    assert_eq!(set.generation(), 5);

    set.record_write(key(2));
    assert_eq!(set.write_versions().get(&key(2)), Some(&7));
}

#[test]
fn stale_read_detects_read_before_committed_write() {
    // The transaction executed against generation 0 and read key 1.
    let mut candidate = RwSetTracker::with_generation(0);
    candidate.record_read(key(1));

    // A predecessor committed a write to key 1 at version 1.
    let mut committed = RwSetTracker::new();
    committed.record_write(key(1));

    assert_eq!(candidate.stale_read_keys(&committed), vec![key(1)]);
    assert!(candidate.has_stale_reads(&committed));
}

#[test]
fn read_after_committed_write_is_not_stale() {
    let mut committed = RwSetTracker::new();
    committed.record_write(key(1));

    // The transaction started from the committed clock and saw that write.
    let mut candidate = RwSetTracker::with_generation(committed.write_clock());
    candidate.record_read(key(1));

    assert!(candidate.stale_read_keys(&committed).is_empty());
    assert!(!candidate.has_stale_reads(&committed));
}

#[test]
fn stale_prefix_read_detects_later_creation_in_range() {
    let mut candidate = RwSetTracker::with_generation(0);
    candidate.record_read_prefix(vec![0x01]);
    candidate.record_read(RwKey::new(vec![0x01, 0xAA]));

    let mut committed = RwSetTracker::new();
    committed.record_write(RwKey::new(vec![0x01, 0xBB]));

    assert_eq!(
        candidate.stale_read_keys(&committed),
        vec![RwKey::new(vec![0x01])]
    );
}

#[test]
fn merge_committed_accumulates_writes_and_clock() {
    let mut committed = RwSetTracker::new();
    let first = tracker(&[1], &[10]);
    let second = tracker(&[], &[11]);

    committed.merge_committed(&first);
    committed.merge_committed(&second);

    assert!(committed.wrote(&key(10)));
    assert!(committed.wrote(&key(11)));
    assert_eq!(committed.write_set().len(), 2);
    assert_eq!(committed.write_clock(), second.write_clock());

    // The merged set answers structural conflict questions directly.
    let later = tracker(&[11], &[]);
    assert!(committed.has_conflict(&later));
}

#[test]
fn merge_committed_keeps_highest_version_per_key() {
    let mut committed = RwSetTracker::new();
    let mut early = RwSetTracker::with_generation(0);
    early.record_write(key(1));
    let mut late = RwSetTracker::with_generation(10);
    late.record_write(key(1));
    late.record_write(key(2));

    committed.merge_committed(&late);
    committed.merge_committed(&early);

    assert_eq!(committed.write_versions().get(&key(1)), Some(&11));
    assert_eq!(committed.write_clock(), 12);
}

#[test]
fn set_generation_raises_write_clock() {
    let mut set = RwSetTracker::new();
    set.set_generation(42);
    set.record_write(key(1));

    assert_eq!(set.generation(), 42);
    assert_eq!(set.write_versions().get(&key(1)), Some(&43));
}

#[test]
fn clear_resets_observations_but_keeps_generation() {
    let mut set = RwSetTracker::with_generation(7);
    set.record_read(key(1));
    set.record_absent_read(key(2));
    set.record_write(key(3));
    set.record_read_prefix(vec![0x04]);
    set.record_notify_event(key(5));
    set.record_log_event(key(6));
    set.set_gas_used(11);
    set.reserve_read_capacity(16);

    set.clear();

    assert!(!set.has_reads() && !set.has_writes());
    assert!(!set.has_absent_reads() && !set.has_read_prefixes());
    assert!(!set.has_events());
    assert_eq!(set.total_accesses(), 0);
    assert_eq!(set.gas_used, 0);
    assert!(set.is_empty());
    assert_eq!(set.generation(), 7);
    assert_eq!(set.write_clock(), 7);
}

#[test]
fn empty_trackers_never_conflict() {
    let empty = RwSetTracker::new();
    assert!(empty.is_empty());
    assert!(!empty.has_conflict(&empty));
    assert!(empty.stale_read_keys(&empty).is_empty());
}

#[test]
fn has_conflict_uses_exact_key_equality() {
    let mut a = RwSetTracker::new();
    a.record_write(RwKey::new(vec![0x01]));
    let mut b = RwSetTracker::new();
    b.record_write(RwKey::new(vec![0x01, 0x00]));

    // A prefix is not an equality match: only scanned ranges are prefixes.
    assert!(!a.has_conflict(&b));
}

#[test]
fn has_stale_reads_matches_stale_read_keys_without_allocating() {
    let key_exact = RwKey::new(vec![0x01, 0x02]);
    let key_clean = RwKey::new(vec![0x02, 0x03]);
    let key_under_prefix = RwKey::new(vec![0x09, 0x10]);

    let empty_committed = RwSetTracker::new();
    let mut reader = RwSetTracker::with_generation(1);
    reader.record_read(key_exact.clone());
    reader.record_read(key_clean.clone());
    assert!(!reader.has_stale_reads(&empty_committed));
    assert_eq!(
        reader.has_stale_reads(&empty_committed),
        !reader.stale_read_keys(&empty_committed).is_empty()
    );

    let mut writer = RwSetTracker::with_generation(1);
    writer.record_write(key_under_prefix);
    let mut committed = RwSetTracker::new();
    committed.merge_committed(&writer);

    // Unrelated exact reads are still clean.
    assert!(!reader.has_stale_reads(&committed));
    assert_eq!(
        reader.has_stale_reads(&committed),
        !reader.stale_read_keys(&committed).is_empty()
    );

    // Adding a matching prefix scan makes it stale.
    let mut prefix_reader = RwSetTracker::with_generation(1);
    prefix_reader.record_read_prefix(RwKey::new(vec![0x09]));
    assert!(prefix_reader.has_stale_reads(&committed));
    assert_eq!(
        prefix_reader.has_stale_reads(&committed),
        !prefix_reader.stale_read_keys(&committed).is_empty()
    );

    // Writing an exact read key at a higher version also makes `reader` stale.
    let mut exact_writer = RwSetTracker::with_generation(2);
    exact_writer.record_write(key_exact);
    committed.merge_committed(&exact_writer);
    assert!(reader.has_stale_reads(&committed));
    assert_eq!(
        reader.has_stale_reads(&committed),
        !reader.stale_read_keys(&committed).is_empty()
    );
}

#[test]
fn conflict_only_tracker_skips_version_maps_but_preserves_conflicts() {
    let mut committed = RwSetTracker::new_conflict_only(0);
    let mut tx_a = RwSetTracker::new_conflict_only(1);
    tx_a.record_read(key(1));
    tx_a.record_write(key(2));

    let mut tx_b = RwSetTracker::new_conflict_only(1);
    tx_b.record_read(key(2));
    tx_b.record_write(key(3));

    assert!(tx_a.read_versions().is_empty());
    assert!(tx_a.write_versions().is_empty());

    committed.merge_committed_owned(tx_a);
    assert!(committed.write_versions().is_empty());
    assert!(committed.wrote(&key(2)));
    assert!(committed.conflicts_with(&tx_b));
}

#[test]
fn sorted_writes_cache_stays_exact_across_mutations_and_large_prefix_checks() {
    let mut committed = RwSetTracker::new_conflict_only(0);
    for idx in 0..100u16 {
        committed.record_write(RwKey::new(vec![0x10, (idx >> 8) as u8, idx as u8]));
    }

    let mut non_matching = RwSetTracker::new_conflict_only(0);
    for prefix_byte in 0x20..0x24u8 {
        non_matching.record_read_prefix(RwKey::new(vec![prefix_byte]));
    }
    // 100 * 4 = 400 > 256 -> populates and queries the sorted write cache twice.
    assert!(!committed.conflicts_with(&non_matching));
    assert!(!committed.conflicts_with(&non_matching));

    // Mutate after cache population; invalidation must make the new key visible.
    committed.record_write(RwKey::new(vec![0x22, 0x01]));
    assert!(committed.conflicts_with(&non_matching));

    // Merging another tracker must also invalidate the sorted cache.
    let mut extra = RwSetTracker::new_conflict_only(0);
    extra.record_write(RwKey::new(vec![0x33, 0x99]));
    committed.merge_committed_owned(extra);
    let mut query_33 = RwSetTracker::new_conflict_only(0);
    for b in [0x30u8, 0x31, 0x32, 0x33] {
        query_33.record_read_prefix(RwKey::new(vec![b]));
    }
    assert!(committed.conflicts_with(&query_33));

    committed.clear();
    assert!(!committed.conflicts_with(&query_33));
}
