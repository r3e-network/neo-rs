use super::*;
use tempfile::TempDir;

fn create_test_db() -> (Arc<DB>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("test_db");

    let mut opts = rocksdb::Options::default();
    opts.create_if_missing(true);

    let db = Arc::new(DB::open(&opts, &path).unwrap());
    (db, tmp)
}

#[test]
fn write_batch_buffer_put_and_flush() {
    let (db, _tmp) = create_test_db();
    let buffer = WriteBatchBuffer::with_defaults(db);

    buffer.put(b"key1", b"value1").unwrap();
    buffer.put(b"key2", b"value2").unwrap();

    assert_eq!(buffer.pending_count(), 2);

    buffer.flush().unwrap();

    assert_eq!(buffer.pending_count(), 0);

    let stats = buffer.stats_snapshot();
    assert_eq!(stats.batches_flushed, 1);
    assert_eq!(stats.operations_written, 2);
}

#[test]
fn failed_flush_retains_operations_for_retry() {
    let (db, tmp) = create_test_db();
    let path = tmp.path().join("test_db");
    drop(db);

    // A read-only handle rejects writes, which is exactly the failure mode a
    // crashing or full disk produces. The buffer must keep the operations so
    // the caller can retry instead of silently losing them.
    let mut opts = rocksdb::Options::default();
    opts.create_if_missing(false);
    let read_only = Arc::new(DB::open_for_read_only(&opts, &path, false).unwrap());
    let buffer = WriteBatchBuffer::with_defaults(read_only);

    buffer.put(b"key1", b"value1").unwrap();
    buffer.put(b"key2", b"value2").unwrap();

    let error = buffer
        .flush()
        .expect_err("a read-only database cannot accept the batch");
    assert!(
        error.to_string().contains("write batch flush failed"),
        "unexpected error: {error}"
    );
    assert_eq!(
        buffer.pending_count(),
        2,
        "failed flush must retain the batch"
    );
    assert_eq!(
        buffer.pending_bytes(),
        b"key1".len() + b"value1".len() + b"key2".len() + b"value2".len()
    );
    assert!(buffer.has_pending());

    // Clearing is the only path that discards staged writes.
    buffer.clear();
    assert_eq!(buffer.pending_count(), 0);
}

#[test]
fn write_batch_buffer_delete() {
    let (db, _tmp) = create_test_db();
    let buffer = WriteBatchBuffer::with_defaults(db.clone());

    // First put a value
    buffer.put(b"key1", b"value1").unwrap();
    buffer.flush().unwrap();

    // Then delete it
    buffer.delete(b"key1").unwrap();
    buffer.flush().unwrap();

    // Verify it's gone
    let result = db.get(b"key1").unwrap();
    assert!(result.is_none());
}

#[test]
fn write_batch_buffer_auto_flush_on_size() {
    let (db, _tmp) = create_test_db();
    let config = WriteBatchConfig {
        max_batch_size: 5,
        max_delay_ms: 10000, // Long delay to ensure size triggers flush
        min_operations: 10,
        max_batch_bytes: 1024 * 1024,
        sync_on_flush: false,
        disable_wal: true,
    };

    let buffer = WriteBatchBuffer::new(db, config);

    // Add 4 items - should not flush yet
    for i in 0..4 {
        buffer.put(format!("key{i}").as_bytes(), b"value").unwrap();
    }

    assert_eq!(buffer.pending_count(), 4);

    // Add 5th item - should trigger auto-flush
    buffer.put(b"key5", b"value").unwrap();

    // May need a small delay for the flush to complete
    std::thread::sleep(Duration::from_millis(10));

    // Should be flushed or very close to it
    assert!(buffer.pending_count() < 5);
}

#[test]
fn write_batch_buffer_clear() {
    let (db, _tmp) = create_test_db();
    let buffer = WriteBatchBuffer::with_defaults(db);

    buffer.put(b"key1", b"value1").unwrap();
    buffer.put(b"key2", b"value2").unwrap();

    assert_eq!(buffer.pending_count(), 2);

    buffer.clear();

    assert_eq!(buffer.pending_count(), 0);
}

#[test]
fn write_batch_stats_snapshot() {
    let stats = WriteBatchStats::new();

    stats.record_flush(10, 1000, 5);
    stats.record_flush(20, 2000, 10);

    let snapshot = stats.snapshot();

    assert_eq!(snapshot.batches_flushed, 2);
    assert_eq!(snapshot.operations_written, 30);
    assert_eq!(snapshot.bytes_written, 3000);
    assert_eq!(snapshot.total_flush_duration_ms, 15);

    assert_eq!(snapshot.avg_ops_per_flush(), 15.0);
    assert_eq!(snapshot.avg_bytes_per_flush(), 1500.0);
    assert_eq!(snapshot.avg_flush_duration_ms(), 7.5);
}

#[test]
fn write_batch_config_presets() {
    let high_throughput = WriteBatchConfig::high_throughput();
    assert_eq!(high_throughput.max_batch_size, 5000);
    assert!(high_throughput.disable_wal);

    let durable = WriteBatchConfig::durable();
    assert_eq!(durable.max_batch_size, 100);
    assert!(durable.sync_on_flush);
    assert!(!durable.disable_wal);

    let balanced = WriteBatchConfig::balanced();
    assert_eq!(balanced.max_batch_size, 500);
}

#[test]
fn concurrent_push_and_flush_keep_counters_consistent() {
    const THREADS: usize = 8;
    const OPS_PER_THREAD: usize = 100;

    let (db, _tmp) = create_test_db();
    // Auto-flush is disabled so the explicit flush below races the writers
    // instead of every push serialising itself through the size threshold.
    let config = WriteBatchConfig {
        max_batch_size: usize::MAX,
        max_delay_ms: u64::MAX,
        min_operations: usize::MAX,
        max_batch_bytes: usize::MAX,
        sync_on_flush: false,
        disable_wal: true,
    };
    let buffer = Arc::new(WriteBatchBuffer::new(db, config));

    let flusher = {
        let buffer = Arc::clone(&buffer);
        std::thread::spawn(move || {
            for _ in 0..THREADS * OPS_PER_THREAD {
                buffer
                    .flush()
                    .expect("flushing into an open database must succeed");
                assert!(
                    buffer.counters_match_queue(),
                    "counters drifted from the staged queue after a concurrent flush"
                );
                std::thread::yield_now();
            }
        })
    };

    let writers: Vec<_> = (0..THREADS)
        .map(|thread| {
            let buffer = Arc::clone(&buffer);
            std::thread::spawn(move || {
                for op in 0..OPS_PER_THREAD {
                    let key = format!("key-{thread}-{op}");
                    buffer
                        .put(key.as_bytes(), b"value")
                        .expect("staging a write into a healthy buffer must succeed");
                    assert!(
                        buffer.counters_match_queue(),
                        "counters drifted from the staged queue after a concurrent push"
                    );
                }
            })
        })
        .collect();

    for writer in writers {
        writer.join().expect("writer thread must not panic");
    }
    flusher.join().expect("flusher thread must not panic");

    buffer.force_flush().expect("final flush must succeed");

    let stats = buffer.stats_snapshot();
    assert_eq!(buffer.pending_count(), 0);
    assert_eq!(buffer.pending_bytes(), 0);
    assert_eq!(stats.pending_operations, 0);
    assert_eq!(
        stats.operations_written,
        (THREADS * OPS_PER_THREAD) as u64,
        "every staged operation must reach the database exactly once"
    );
    assert!(buffer.counters_match_queue());
}
