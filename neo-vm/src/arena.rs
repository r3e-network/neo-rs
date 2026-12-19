//! Transaction-scoped bump/region arena for steady-state zero-allocation VM execution.
//!
//! `VmArena` owns contiguous, reusable backing slabs (`bytes`, `ints`, and typed
//! slots) scoped to a single transaction or invocation. Calling [`VmArena::reset`]
//! between transactions rewinds every cursor in `O(1)` while retaining heap
//! capacity, eliminating steady-state `malloc`/`free` churn and enforcing a hard
//! byte ceiling so pathological scripts fail closed before hitting process OOM.
//!
//! Written in 100% safe Rust (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

use std::ops::Range;

/// Default hard memory ceiling for one transaction-scoped [`VmArena`] (16 MiB).
pub const DEFAULT_VM_ARENA_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Default initial byte slab capacity pre-allocated per worker arena (64 KiB).
pub const DEFAULT_VM_ARENA_INITIAL_BYTES: usize = 64 * 1024;

/// Error returned when an arena allocation would exceed its configured ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("VM arena memory ceiling exceeded (requested {requested} bytes, used {used}, max {max})")]
pub struct ArenaLimitError {
    /// Bytes requested by the failing allocation.
    pub requested: usize,
    /// Bytes already accounted in the arena.
    pub used: usize,
    /// Configured maximum byte budget for this arena.
    pub max: usize,
}

/// Handle referencing an immutable slice allocated inside [`VmArena`]'s byte slab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArenaSlice {
    start: u32,
    len: u32,
}

impl ArenaSlice {
    /// Returns the byte length of this slice.
    #[inline]
    #[must_use]
    pub const fn len(self) -> usize {
        self.len as usize
    }

    /// Returns `true` when this slice has zero bytes.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    /// Returns the underlying byte range inside the arena slab.
    #[inline]
    #[must_use]
    pub const fn range(self) -> Range<usize> {
        self.start as usize..(self.start as usize + self.len as usize)
    }
}

/// Handle referencing a 64-bit integer register slot inside [`VmArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArenaIntRef(u32);

impl ArenaIntRef {
    /// Returns the zero-based slot index inside the integer slab.
    #[inline]
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Point-in-time telemetry snapshot for a [`VmArena`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmArenaStats {
    /// Total accounted bytes currently allocated in the arena.
    pub used_bytes: usize,
    /// High-water mark of accounted bytes across all transactions since creation.
    pub peak_bytes: usize,
    /// Retained backing capacity across byte and integer slabs.
    pub capacity_bytes: usize,
    /// Number of allocations served since the last [`VmArena::reset`].
    pub allocations: u64,
    /// Number of [`VmArena::reset`] cycles completed.
    pub resets: u64,
}

/// Reusable, bounded, single-threaded transaction bump arena.
#[derive(Debug)]
pub struct VmArena {
    bytes: Vec<u8>,
    ints: Vec<i64>,
    max_bytes: usize,
    used_bytes: usize,
    peak_bytes: usize,
    allocations: u64,
    resets: u64,
}

impl Default for VmArena {
    fn default() -> Self {
        Self::new(DEFAULT_VM_ARENA_INITIAL_BYTES, DEFAULT_VM_ARENA_MAX_BYTES)
    }
}

impl VmArena {
    /// Creates a new arena pre-reserving `initial_bytes` (clamped to `max_bytes`).
    #[must_use]
    pub fn new(initial_bytes: usize, max_bytes: usize) -> Self {
        let reserve = initial_bytes.min(max_bytes);
        Self {
            bytes: Vec::with_capacity(reserve),
            ints: Vec::with_capacity(256),
            max_bytes,
            used_bytes: 0,
            peak_bytes: 0,
            allocations: 0,
            resets: 0,
        }
    }

    #[inline]
    fn charge(&mut self, requested: usize) -> Result<(), ArenaLimitError> {
        let next = self
            .used_bytes
            .checked_add(requested)
            .ok_or(ArenaLimitError {
                requested,
                used: self.used_bytes,
                max: self.max_bytes,
            })?;
        if next > self.max_bytes {
            return Err(ArenaLimitError {
                requested,
                used: self.used_bytes,
                max: self.max_bytes,
            });
        }
        self.used_bytes = next;
        if next > self.peak_bytes {
            self.peak_bytes = next;
        }
        self.allocations = self.allocations.saturating_add(1);
        Ok(())
    }

    /// Copies `src` into the contiguous byte slab and returns its handle.
    pub fn alloc_bytes(&mut self, src: &[u8]) -> Result<ArenaSlice, ArenaLimitError> {
        let start = u32::try_from(self.bytes.len()).map_err(|_| ArenaLimitError {
            requested: src.len(),
            used: self.used_bytes,
            max: self.max_bytes,
        })?;
        let len = u32::try_from(src.len()).map_err(|_| ArenaLimitError {
            requested: src.len(),
            used: self.used_bytes,
            max: self.max_bytes,
        })?;
        self.charge(src.len())?;
        self.bytes.extend_from_slice(src);
        Ok(ArenaSlice { start, len })
    }

    /// Resolves a previously allocated [`ArenaSlice`] to a borrowed byte slice.
    #[inline]
    #[must_use]
    pub fn bytes(&self, slice: ArenaSlice) -> &[u8] {
        &self.bytes[slice.range()]
    }

    /// Allocates one `i64` slot inside the integer slab and returns its handle.
    pub fn alloc_int(&mut self, value: i64) -> Result<ArenaIntRef, ArenaLimitError> {
        let idx = u32::try_from(self.ints.len()).map_err(|_| ArenaLimitError {
            requested: size_of::<i64>(),
            used: self.used_bytes,
            max: self.max_bytes,
        })?;
        self.charge(size_of::<i64>())?;
        self.ints.push(value);
        Ok(ArenaIntRef(idx))
    }

    /// Reads the `i64` stored at `handle`.
    #[inline]
    #[must_use]
    pub fn int(&self, handle: ArenaIntRef) -> i64 {
        self.ints[handle.index()]
    }

    /// Overwrites the `i64` stored at `handle`.
    #[inline]
    pub fn set_int(&mut self, handle: ArenaIntRef, value: i64) {
        self.ints[handle.index()] = value;
    }

    /// Rewinds all arena cursors in `O(1)` while retaining heap capacities.
    #[inline]
    pub fn reset(&mut self) {
        self.bytes.clear();
        self.ints.clear();
        self.used_bytes = 0;
        self.allocations = 0;
        self.resets = self.resets.saturating_add(1);
    }

    /// Returns a telemetry snapshot of current usage, peak, and retained capacity.
    #[must_use]
    pub fn stats(&self) -> VmArenaStats {
        VmArenaStats {
            used_bytes: self.used_bytes,
            peak_bytes: self.peak_bytes,
            capacity_bytes: self
                .bytes
                .capacity()
                .saturating_add(self.ints.capacity().saturating_mul(size_of::<i64>())),
            allocations: self.allocations,
            resets: self.resets,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_allocates_resets_without_releasing_capacity_and_enforces_cap() {
        let mut arena = VmArena::new(128, 64);
        let s1 = arena.alloc_bytes(b"hello world").expect("alloc s1");
        let i1 = arena.alloc_int(42).expect("alloc i1");
        assert_eq!(arena.bytes(s1), b"hello world");
        assert_eq!(arena.int(i1), 42);
        arena.set_int(i1, -7);
        assert_eq!(arena.int(i1), -7);
        assert_eq!(arena.stats().used_bytes, 11 + 8);
        assert_eq!(arena.stats().allocations, 2);

        // Oversized allocation fails closed without advancing `used_bytes`.
        let err = arena.alloc_bytes(&[0u8; 50]).expect_err("must hit ceiling");
        assert_eq!(err.max, 64);
        assert_eq!(arena.stats().used_bytes, 19);

        let cap_before = arena.stats().capacity_bytes;
        arena.reset();
        let after = arena.stats();
        assert_eq!(after.used_bytes, 0);
        assert_eq!(after.peak_bytes, 19);
        assert_eq!(after.allocations, 0);
        assert_eq!(after.resets, 1);
        assert_eq!(after.capacity_bytes, cap_before);
    }
}
