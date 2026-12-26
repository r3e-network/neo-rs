//! `NCSP v3` cutoff state ledger prefixes, frame kinds, and batch sizes.

use std::time::Duration;

pub(super) const LEDGER_ID: i32 = -4;
pub(super) const STATE_SERVICE_ID: i32 = i32::MIN;
pub(super) const PREFIX_TRANSACTION: u8 = 11;

/// State batch size for optimized writing. 131072 entries per batch balances
/// memory usage with write efficiency. Larger batches reduce commit overhead
/// but increase peak memory usage linearly.
pub(super) const STATE_BATCH: usize = 131_072;
pub(in crate::sync::ncsp) const ANCHOR_KIND_BLOCKS: u8 = 1;
pub(in crate::sync::ncsp) const ANCHOR_KIND_WINDOW_TX: u8 = 3;
pub(in crate::sync::ncsp) const ANCHOR_KIND_HISTORY: u8 = 4;
pub(in crate::sync::ncsp) const ANCHOR_KIND_STUB: u8 = 5;
pub(super) const RECORD_KIND_HASH_ONLY: u8 = 0x03;
pub(in crate::sync::ncsp) const WINDOW_FRAME_BLOCKS: usize = 65_536;
/// Soft uncompressed payload budget for Section 4 & Section 5 frames so large
/// contract values or window transactions never overflow the 64 MiB frame cap.
pub(in crate::sync::ncsp) const SECTION_FRAME_SOFT_BYTES: usize = 16 * 1024 * 1024;
/// Durable sentinel key under `STATE_SERVICE_ID` (`i32::MIN`, excluded from MPT
/// plain state) marking an in-flight NCSP v3 import until Phase 4 cryptographic
/// verification and durable flush succeed.
pub(in crate::sync::ncsp) const PREFIX_NCSP_IMPORT_IN_PROGRESS: u8 = 0xFD;
pub(super) const HASH_KEY_SUFFIX: usize = 1 + 32;
pub(super) const STUB_KEY_SUFFIX: usize = 1 + 32 + 20;
pub(in crate::sync::ncsp) const PIPELINE_SHUTDOWN: Duration = Duration::from_secs(30);
