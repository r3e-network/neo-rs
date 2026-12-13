use super::*;
use crate::persistence::store::StoreKeySpace;
use rocksdb::checkpoint::Checkpoint;
// These methods form the operational API for RocksDbStore (fast-sync, cache
// management, diagnostics). The struct is crate-private, so methods that are
// not yet reached through the store trait or in-crate callers are individually
// marked; the trait-wired ones need no mark.
impl RocksDbStore {
    /// Enables fast sync mode optimizations (disable WAL, reduce fsync).
    ///
    /// Auto compaction is deliberately **not** disabled here. A long import
    /// runs for hours, and with compaction off RocksDB accumulated hundreds of
    /// level-0 files that never merged downwards; every point read then had to
    /// probe the whole L0 backlog, so read throughput decayed monotonically as
    /// the import progressed (and writes eventually stalled at the L0 stop
    /// trigger). The speed win of skipping compaction is paid back many times
    /// over by that read amplification, so the WAL is the only fast-sync knob
    /// that gets switched off.
    pub fn enable_fast_sync_mode(&self) {
        // Switch to high-throughput batch config (disable WAL, no fsync)
        *self.batch_config.write() = WriteBatchConfig::high_throughput();

        debug!(target: "neo", "enabled fast sync mode optimizations (WAL disabled, auto compaction kept enabled)");
    }

    /// Disables fast sync mode optimizations.
    pub fn disable_fast_sync_mode(&self) {
        // Restore balanced batch config (WAL enabled)
        *self.batch_config.write() = WriteBatchConfig::durable();
        debug!(target: "neo", "disabled fast sync mode optimizations (WAL restored)");
    }

    /// Enables catch-up mode: large batches and no fsync, with the WAL kept on.
    ///
    /// Fast sync mode turns the WAL off, which leaves every write in the
    /// memtable until it is flushed. A node that is killed while catching up
    /// would then lose all blocks persisted since the last flush and download
    /// them again. Catch-up mode keeps the WAL, so a process crash loses
    /// nothing; only a power failure can undo the unsynced tail, and the
    /// network supplies those blocks again.
    pub fn enable_catch_up_mode(&self) {
        *self.batch_config.write() = WriteBatchConfig::catch_up();
        debug!(target: "neo", "enabled catch-up mode (large batches, no fsync, WAL kept on)");
    }

    /// Disables catch-up mode, back to the batch configuration the store was
    /// opened with (the operator's `NEO_ROCKSDB_BATCH_PROFILE`).
    ///
    /// Unlike the import, which ends on the durable preset, a catch-up is a
    /// phase of the regular operation: the node that chose `balanced` or
    /// `high_throughput` keeps that choice once it is synced.
    pub fn disable_catch_up_mode(&self) {
        *self.batch_config.write() = self.opening_batch_config;
        debug!(target: "neo", "disabled catch-up mode (opening batch configuration restored)");
    }

    /// Runs a blocking, full-range manual compaction over the whole keyspace.
    ///
    /// The store opens a single default column family, so one `compact_range`
    /// covers every key. Pending buffered writes and memtables are flushed
    /// first: values still in memory are invisible to compaction and would
    /// otherwise be written back into level 0 right after it finishes.
    ///
    /// Returns once RocksDB reports the compaction complete, so callers can log
    /// the elapsed time as a one-time maintenance step.
    pub fn compact_all(&self) -> StorageResult<()> {
        self.flush_batch_writes()?;

        let mut flush_options = rocksdb::FlushOptions::default();
        flush_options.set_wait(true);
        self.db.flush_opt(&flush_options).map_err(|err| {
            StorageError::CommitFailed(format!("RocksDB pre-compaction flush failed: {err}"))
        })?;

        self.db.compact_range::<&[u8], &[u8]>(None, None);
        Ok(())
    }

    /// Returns the storage-engine cache counters for this database.
    ///
    /// Block and row cache numbers come from the live `Cache` handles the
    /// database was opened with, which is the only source for the row cache:
    /// RocksDB publishes no row-cache property. Index, filter and data-block
    /// sizes come from the aggregated table properties, so they describe
    /// flushed SST files only; values still in a memtable are not counted.
    pub fn cache_stats(&self) -> StoreCacheStats {
        let table_block_sizes = self
            .db
            .property_value("rocksdb.aggregated-table-properties")
            .ok()
            .flatten()
            .map(|properties| {
                (
                    property_bytes(&properties, "index block size"),
                    property_bytes(&properties, "filter block size"),
                    property_bytes(&properties, "data block size"),
                )
            })
            .unwrap_or((None, None, None));
        StoreCacheStats {
            block_cache: self.caches.block_cache_usage(),
            row_cache: self.caches.row_cache_usage(),
            index_size: table_block_sizes.0,
            filter_size: table_block_sizes.1,
            data_block_size: table_block_sizes.2,
            estimate_table_readers_mem: self
                .db
                .property_int_value("rocksdb.estimate-table-readers-mem")
                .ok()
                .flatten()
                .and_then(|bytes| usize::try_from(bytes).ok()),
        }
    }

    /// Returns the per-level SST file counts, lowest level first.
    ///
    /// Level 0 accumulates one file per memtable flush, so its count is the
    /// cheapest signal that background compaction is (not) keeping up: a
    /// monotonically growing L0 count means reads are paying an ever larger
    /// file fan-out per lookup.
    pub fn level_file_counts(&self) -> Vec<(u32, u64)> {
        (0..=6u32)
            .filter_map(|level| {
                self.db
                    .property_int_value(&format!("rocksdb.num-files-at-level{level}"))
                    .ok()
                    .flatten()
                    .map(|count| (level, count))
            })
            .collect()
    }

    /// Measures the database's live entries, grouped by their first `prefix_len`
    /// key bytes. A key shorter than that forms a group of its own full key.
    ///
    /// This crate's RocksDB bindings expose no size estimate per key range, so
    /// every entry is streamed once. The iterator takes no snapshot, which
    /// would pin the memtables for the whole scan and stall writes on a busy
    /// node, and it bypasses the block cache, so the scan does not evict the
    /// node's working set. Entries still waiting in the write buffer are not
    /// counted. Entries arrive in key order, so a group is one contiguous run.
    ///
    /// A read error ends the scan and is returned: a partial report is never
    /// presented as the whole database.
    pub fn key_space_sizes(&self, prefix_len: usize) -> StorageResult<StoreKeySpaceReport> {
        let read_ahead_config = ReadAheadConfig {
            fill_cache: false,
            ..self.read_ahead_config
        };
        let iterator = provider::iterator_from(
            &self.db,
            None,
            &[],
            crate::persistence::seek_direction::SeekDirection::Forward,
            &read_ahead_config,
        );

        let mut report = StoreKeySpaceReport::default();
        for row in iterator {
            let (key, value) = row.map_err(|err| StorageError::Backend {
                message: format!(
                    "RocksDB key-space scan failed after {} entries: {err}",
                    report.entries
                ),
            })?;
            let bytes = (key.len() + value.len()) as u64;
            let prefix = &key[..prefix_len.min(key.len())];
            let same_group = report
                .groups
                .last()
                .is_some_and(|group| group.prefix == prefix);
            if !same_group {
                report.groups.push(StoreKeySpace {
                    prefix: prefix.to_vec(),
                    entries: 0,
                    bytes: 0,
                });
            }
            // The group was pushed above when the run changed.
            let group = report.groups.last_mut().expect("group just pushed");
            group.entries += 1;
            group.bytes += bytes;
            report.entries += 1;
            report.bytes += bytes;
        }
        // A stable sort: groups of equal size keep their key order.
        report
            .groups
            .sort_by_key(|group| std::cmp::Reverse(group.bytes));
        Ok(report)
    }

    /// Flushes buffered writes and makes them durable.
    ///
    /// WAL-backed writes are already crash-durable once the WAL is synced, so a
    /// WAL sync suffices. Fast-sync batches disable the WAL, which means the only
    /// durable copy lives in the memtable; those require a checked memtable flush
    /// instead, otherwise a crash silently loses the writes that were reported as
    /// durable.
    pub fn try_flush_durable(&self) -> StorageResult<()> {
        self.flush_batch_writes()?;

        self.db.flush_wal(true).map_err(|err| {
            StorageError::CommitFailed(format!("RocksDB durable WAL flush failed: {err}"))
        })?;

        // WAL-disabled writes have no durable copy until their memtable reaches
        // disk. Compare monotonic generations so concurrent WAL-disabled writes
        // during `flush_opt` cannot have their flush requirement cleared.
        let observed_gen = self.wal_disabled_write_gen.load(Ordering::Acquire);
        let memtable_only = self.batch_config.read().disable_wal
            || observed_gen > self.flushed_memtable_gen.load(Ordering::Acquire);
        if !memtable_only {
            return Ok(());
        }

        let mut flush_options = rocksdb::FlushOptions::default();
        flush_options.set_wait(true);
        self.db.flush_opt(&flush_options).map_err(|err| {
            StorageError::CommitFailed(format!("RocksDB durable memtable flush failed: {err}"))
        })?;
        self.flushed_memtable_gen
            .fetch_max(observed_gen, Ordering::Release);
        Ok(())
    }

    /// Force flush all memtables to disk.
    pub fn flush_memtables(&self) {
        if let Err(err) = self.db.flush_wal(true) {
            warn!(target: "neo", error = %err, "failed to flush WAL");
        }
        if let Err(err) = self.db.flush_opt(&rocksdb::FlushOptions::default()) {
            warn!(target: "neo", error = %err, "failed to flush memtables");
        }
    }

    /// Returns memory usage statistics.
    pub fn memory_usage(&self) -> Option<(u64, u64)> {
        self.db
            .property_int_value("rocksdb.cur-size-active-mem-table")
            .ok()
            .flatten()
            .map(|active| {
                let total = self
                    .db
                    .property_int_value("rocksdb.cur-size-all-mem-tables")
                    .ok()
                    .flatten()
                    .unwrap_or(0);
                (active, total)
            })
    }

    /// Enables or disables block checksum verification for reads and scans.
    /// Verification is on by default; disabling it weakens corruption detection.
    pub fn set_verify_checksums(&mut self, enable: bool) {
        self.read_ahead_config.verify_checksums = enable;
    }

    /// Enables read caching with the specified configuration.
    pub fn enable_read_cache(&mut self, config: ReadCacheConfig) {
        self.read_cache = Some(Arc::new(StorageReadCache::new(config)));
        debug!(target: "neo", "enabled read cache");
    }

    /// Disables read caching.
    pub fn disable_read_cache(&mut self) {
        self.read_cache = None;
        debug!(target: "neo", "disabled read cache");
    }

    /// Gets read cache statistics if caching is enabled.
    pub fn read_cache_stats(
        &self,
    ) -> Option<crate::persistence::read_cache::ReadCacheStatsSnapshot> {
        self.read_cache.as_ref().map(|c| c.stats())
    }

    /// Clears the read cache.
    pub fn clear_read_cache(&self) {
        if let Some(ref cache) = self.read_cache {
            cache.clear();
            debug!(target: "neo", "read cache cleared");
        }
    }

    /// Returns batch commit statistics.
    pub fn batch_commit_stats(&self) -> WriteBatchStatsSnapshot {
        self.batch_committer.buffer.stats_snapshot()
    }

    /// Copies the database to `path` while writes continue.
    ///
    /// RocksDB takes the copy from its own consistent view, so it is safe for a
    /// live node; a file-level copy of the open directory is not, because it
    /// races compaction and splits the WAL from the manifest. Buffered writes are
    /// pushed to RocksDB first, and a WAL-disabled memtable is flushed, because
    /// the checkpoint carries the WAL but not an unflushed memtable. `path` must
    /// not exist.
    pub fn checkpoint(&self, path: &Path) -> StorageResult<()> {
        self.try_flush_durable()?;

        Checkpoint::new(self.db.as_ref())
            .and_then(|checkpoint| checkpoint.create_checkpoint(path))
            .map_err(|err| StorageError::CommitFailed(format!("RocksDB checkpoint failed: {err}")))
    }

    /// Forces a flush of pending batch writes.
    ///
    /// A batch that carried writes supersedes cached reads, and the buffer does
    /// not report which keys it wrote, so the cache is dropped wholesale once the
    /// write succeeded. A failed flush leaves both the buffer and the cache
    /// untouched so the caller can retry.
    pub fn flush_batch_writes(&self) -> StorageResult<()> {
        let pending = self.batch_committer.buffer.pending_count();
        if pending == 0 {
            return Ok(());
        }
        let wal_disabled = self.batch_committer.buffer.config().disable_wal;
        self.batch_committer.buffer.force_flush()?;
        if wal_disabled {
            self.wal_disabled_write_gen.fetch_add(1, Ordering::AcqRel);
        }
        self.invalidate_all_reads();
        Ok(())
    }
}
