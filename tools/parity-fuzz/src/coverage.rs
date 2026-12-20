//! Lock-free 65,536-slot edge-coverage bitmap, persistence, and structure-aware seed mutator.

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

/// Number of edge slots in the AFL++-style coverage bitmap.
pub(crate) const BITMAP_SIZE: usize = 65_536;

/// Lock-free shared edge-coverage map updated concurrently by fuzz workers.
pub(crate) struct CoverageBitmap {
    slots: Box<[AtomicU8; BITMAP_SIZE]>,
}

impl std::fmt::Debug for CoverageBitmap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoverageBitmap")
            .field("active_edges", &self.active_edges())
            .finish()
    }
}

impl Default for CoverageBitmap {
    fn default() -> Self {
        Self::new()
    }
}

impl CoverageBitmap {
    /// Allocates a zero-initialized 65,536-slot coverage bitmap.
    #[must_use]
    pub(crate) fn new() -> Self {
        let vec: Vec<AtomicU8> = (0..BITMAP_SIZE).map(|_| AtomicU8::new(0)).collect();
        let slots: Box<[AtomicU8; BITMAP_SIZE]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("fixed BITMAP_SIZE"));
        Self { slots }
    }

    /// Computes a deterministic edge hash from `(prev_state, curr_state)` and
    /// records a hit-count bucket bit (`1, 2, 4, 8, 16, 32, 64, 128`).
    ///
    /// Returns `true` if this call illuminated a previously unseen `(edge, bucket)` pair.
    #[inline]
    pub(crate) fn record_edge(&self, prev: u64, curr: u64, local_hits: u32) -> bool {
        let mixed = prev
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(17)
            ^ curr.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let idx = (mixed as usize) & (BITMAP_SIZE - 1);
        let bucket = hit_bucket(local_hits);
        let prev_val = self.slots[idx].fetch_or(bucket, Ordering::Relaxed);
        (prev_val & bucket) == 0
    }

    /// Returns how many edge slots have been hit at least once.
    #[must_use]
    pub(crate) fn active_edges(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.load(Ordering::Relaxed) != 0)
            .count()
    }

    /// Atomically persists the raw 65,536-byte bitmap for cross-session soak resume.
    pub(crate) fn save_to_file(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let bytes: Vec<u8> = self
            .slots
            .iter()
            .map(|s| s.load(Ordering::Relaxed))
            .collect();
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    /// Merges a previously persisted bitmap from `path` into `self` if present.
    pub(crate) fn load_from_file(&self, path: &Path) -> Result<bool, String> {
        if !path.exists() {
            return Ok(false);
        }
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        if bytes.len() != BITMAP_SIZE {
            return Err(format!(
                "bitmap size mismatch at {}: expected {BITMAP_SIZE}, got {}",
                path.display(),
                bytes.len()
            ));
        }
        for (slot, &b) in self.slots.iter().zip(&bytes) {
            if b != 0 {
                slot.fetch_or(b, Ordering::Relaxed);
            }
        }
        Ok(true)
    }
}

#[inline]
const fn hit_bucket(hits: u32) -> u8 {
    match hits {
        0 | 1 => 1 << 0,
        2 => 1 << 1,
        3 => 1 << 2,
        4..=7 => 1 << 3,
        8..=15 => 1 << 4,
        16..=31 => 1 << 5,
        32..=127 => 1 << 6,
        _ => 1 << 7,
    }
}

/// Deterministic fast PRNG (SplitMix64) for lock-free fuzz threads.
#[derive(Debug, Clone)]
pub(crate) struct FuzzRng {
    state: u64,
}

impl FuzzRng {
    /// Creates a new generator from a 64-bit seed.
    #[must_use]
    pub(crate) const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Returns the next pseudo-random `u64`.
    #[inline]
    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Generates an integer in `0..upper` (returns `0` when `upper == 0`).
    #[inline]
    pub(crate) fn range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    /// Fills `buf` with pseudo-random bytes.
    pub(crate) fn fill_bytes(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

/// Applies AFL-style havoc / boundary-dictionary / cross-seed splice mutations to `input`.
pub(crate) fn mutate_seed(rng: &mut FuzzRng, corpus: &[Vec<u8>], input: &mut Vec<u8>) {
    const INTERESTING_BYTES: &[u8] = &[
        0x00, 0x01, 0x02, 0x0F, 0x10, 0x11, 0x20, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x57, 0x7F,
        0x80, 0xFE, 0xFF,
    ];
    if input.is_empty() {
        input.resize(32, 0);
        rng.fill_bytes(input);
        return;
    }
    let ops = 1 + rng.range(5);
    for _ in 0..ops {
        match rng.range(7) {
            0 => {
                // Bit flip
                let pos = rng.range(input.len());
                input[pos] ^= 1u8 << rng.range(8);
            }
            1 => {
                // Byte overwrite with interesting protocol constant
                let pos = rng.range(input.len());
                input[pos] = INTERESTING_BYTES[rng.range(INTERESTING_BYTES.len())];
            }
            2 => {
                // Small arithmetic tweak
                let pos = rng.range(input.len());
                let delta = (rng.range(7) as i8) - 3;
                input[pos] = input[pos].wrapping_add(delta as u8);
            }
            3 if input.len() < 2048 => {
                // Insert random byte
                let pos = rng.range(input.len());
                let val = (rng.next_u64() & 0xFF) as u8;
                input.insert(pos, val);
            }
            4 if input.len() > 8 => {
                // Truncate/remove byte
                let pos = rng.range(input.len());
                input.remove(pos);
            }
            5 if !corpus.is_empty() => {
                // Cross-seed splice crossover with another corpus entry
                let other = &corpus[rng.range(corpus.len())];
                if !other.is_empty() {
                    let cut_a = rng.range(input.len());
                    let cut_b = rng.range(other.len());
                    let take = (other.len() - cut_b).min(256);
                    input.truncate(cut_a);
                    input.extend_from_slice(&other[cut_b..cut_b + take]);
                    if input.len() > 2048 {
                        input.truncate(2048);
                    }
                }
            }
            6 if corpus.len() >= 2 && input.len() > 4 => {
                // Double-point gene swap from another corpus entry
                let other = &corpus[rng.range(corpus.len())];
                if other.len() >= 4 {
                    let dst = rng.range(input.len() - 2);
                    let src = rng.range(other.len() - 2);
                    let span = (1 + rng.range(16))
                        .min(input.len() - dst)
                        .min(other.len() - src);
                    input[dst..dst + span].copy_from_slice(&other[src..src + span]);
                }
            }
            _ => {
                let pos = rng.range(input.len());
                input[pos] = (rng.next_u64() & 0xFF) as u8;
            }
        }
    }
}
