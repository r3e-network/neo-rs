//! Shared lookup counters for the workspace caches.
//!
//! Every cache reports the same three lookup counters (hits, misses and
//! evictions) and the same hit-rate definition. They are owned here once; a
//! cache embeds [`CacheCounters`] and keeps only its specialist counters next
//! to it.

use core::sync::atomic::{AtomicU64, Ordering};

/// Atomic hit, miss and eviction counters of one cache.
#[derive(Debug, Default)]
pub struct CacheCounters {
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
}

impl CacheCounters {
    /// Creates zeroed counters.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Records a lookup served from the cache and returns the hit count before
    /// it, for caches that act on every n-th hit.
    #[inline]
    pub fn record_hit(&self) -> u64 {
        self.hits.fetch_add(1, Ordering::Relaxed)
    }

    /// Records a lookup the cache could not serve.
    #[inline]
    pub fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Records `count` lookups served from the cache in a single atomic update.
    #[inline]
    pub fn record_hits(&self, count: u64) {
        if count > 0 {
            self.hits.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Records `count` lookups the cache could not serve in a single atomic update.
    #[inline]
    pub fn record_misses(&self, count: u64) {
        if count > 0 {
            self.misses.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Records one entry dropped to honour a bound.
    #[inline]
    pub fn record_eviction(&self) {
        self.evictions.fetch_add(1, Ordering::Relaxed);
    }

    /// Takes a consistent-enough point-in-time copy of the three counters.
    #[must_use]
    pub fn snapshot(&self) -> CacheCountersSnapshot {
        CacheCountersSnapshot {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }
}

/// Point-in-time copy of the hit, miss and eviction counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheCountersSnapshot {
    /// Lookups served from the cache.
    pub hits: u64,
    /// Lookups the cache could not serve.
    pub misses: u64,
    /// Entries dropped to honour a bound.
    pub evictions: u64,
}

impl CacheCountersSnapshot {
    /// Fraction of lookups served from the cache; `0.0` before the first lookup.
    #[must_use]
    pub fn hit_rate(&self) -> f64 {
        hit_rate(self.hits, self.misses)
    }
}

/// Ratio of `hits` to all lookups; `0.0` when nothing was looked up.
#[must_use]
pub fn hit_rate(hits: u64, misses: u64) -> f64 {
    let total = hits + misses;
    if total == 0 {
        0.0
    } else {
        hits as f64 / total as f64
    }
}

/// [`hit_rate`] as a percentage in `0.0..=100.0`.
#[must_use]
pub fn hit_rate_percent(hits: u64, misses: u64) -> f64 {
    hit_rate(hits, misses) * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_start_at_zero_and_report_each_event_once() {
        let counters = CacheCounters::new();
        assert_eq!(counters.snapshot(), CacheCountersSnapshot::default());

        counters.record_hit();
        counters.record_hit();
        counters.record_miss();
        counters.record_eviction();

        let snapshot = counters.snapshot();
        assert_eq!(
            (snapshot.hits, snapshot.misses, snapshot.evictions),
            (2, 1, 1)
        );
    }

    #[test]
    fn hit_rate_is_zero_before_the_first_lookup() {
        assert_eq!(CacheCountersSnapshot::default().hit_rate(), 0.0);
    }

    #[test]
    fn hit_rate_counts_hits_over_all_lookups() {
        let snapshot = CacheCountersSnapshot {
            hits: 3,
            misses: 1,
            evictions: 9,
        };
        assert_eq!(snapshot.hit_rate(), 0.75);
    }
}
