//! Live observations of block application VM work. A caller may be replaying a
//! block or running a speculative attempt. Nothing here provides a verdict.

use super::{ApplicationEngine, ExecutionStats, UInt256};
use neo_protocol::payloads::Transaction;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const SLOW: Duration = Duration::from_secs(30);
const SLOTS: usize = 128;

/// A node-local sample of block application calls, including speculative work.
/// It conveys no confirmation, execution result or account information.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct BlockVmActivity {
    /// Concurrent calls observed during this sample.
    pub tracked: usize,
    /// Longest elapsed time in milliseconds, zero when idle.
    pub oldest_ms: u64,
    /// Attempts without a free monitoring slot. Execution still proceeds.
    pub untracked_total: u64,
    /// Ended attempts that occupied a slot for at least 30 seconds.
    pub slow_total: u64,
    /// Height of the longest running attempt, only after 30 seconds.
    pub oldest_block: Option<u32>,
    /// Its unsigned transaction ID. Never put this value in metric labels.
    pub oldest_txid: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Active {
    started: Instant,
    height: u32,
    txid: UInt256,
}

#[derive(Debug)]
pub(super) struct Monitor {
    slots: Box<[Mutex<Option<Active>>]>,
    untracked: AtomicU64,
    slow: AtomicU64,
}

pub(super) struct Guard<'a> {
    slot: &'a Mutex<Option<Active>>,
    slow: &'a AtomicU64,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let finished = Instant::now();
        let entry = self.slot.lock().take();
        if let Some(entry) = entry
            && finished.saturating_duration_since(entry.started) >= SLOW
        {
            self.slow.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Monitor {
    fn new() -> Self {
        Self {
            slots: (0..SLOTS).map(|_| Mutex::new(None)).collect(),
            untracked: AtomicU64::new(0),
            slow: AtomicU64::new(0),
        }
    }

    fn begin(&self, height: u32, txid: UInt256, started: Instant) -> Option<Guard<'_>> {
        // Each lock covers only a small copy. Never hold one across execution,
        // hash formatting, I/O, or a callback. Saturation skips telemetry only.
        for slot in &self.slots {
            if let Some(mut state) = slot.try_lock()
                && state.is_none()
            {
                *state = Some(Active {
                    started,
                    height,
                    txid,
                });
                return Some(Guard {
                    slot,
                    slow: &self.slow,
                });
            }
        }
        self.untracked.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn sample(&self, now: Instant) -> BlockVmActivity {
        let mut out = BlockVmActivity::default();
        let mut oldest: Option<Active> = None;
        for slot in &self.slots {
            let active = *slot.lock();
            if let Some(entry) = active {
                out.tracked += 1;
                if oldest.is_none_or(|prev| entry.started < prev.started) {
                    oldest = Some(entry);
                }
            }
        }
        if let Some(first) = oldest {
            let age = now.saturating_duration_since(first.started);
            out.oldest_ms = u64::try_from(age.as_millis()).unwrap_or(u64::MAX);
            if age >= SLOW {
                out.oldest_block = Some(first.height);
                out.oldest_txid = Some(first.txid.to_string());
            }
        }
        out.untracked_total = self.untracked.load(Ordering::Relaxed);
        out.slow_total = self.slow.load(Ordering::Relaxed);
        out
    }
}

impl ExecutionStats {
    /// Enable bounded activity reporting on this system. Repeated activation
    /// preserves outstanding calls and counters.
    pub fn enable_block_vm_monitor(&self) {
        self.block_vm.get_or_init(Monitor::new);
    }

    /// Read activity without acquiring a ledger snapshot or a mempool lock.
    #[must_use]
    pub fn block_vm_activity(&self) -> Option<BlockVmActivity> {
        Some(self.block_vm.get()?.sample(Instant::now()))
    }

    pub(super) fn track_block_vm(&self, engine: &ApplicationEngine) -> Option<Guard<'_>> {
        let monitor = self.block_vm.get()?;
        let height = engine.persisting_block()?.index();
        let tx = engine
            .script_container()?
            .as_any()
            .downcast_ref::<Transaction>()?;
        monitor.begin(height, tx.try_hash().ok()?, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NeoSystem;
    use neo_execution::native::{GasToken, NativeHelpers};
    use neo_primitives::UInt160;
    use neo_protocol::ProtocolSettings;
    use neo_vm::VmState;

    #[test]
    fn disclose_only_the_longest_running_call_at_the_exact_warning_threshold() {
        let stats = ExecutionStats::default();
        assert!(stats.block_vm_activity().is_none());
        stats.enable_block_vm_monitor();
        let monitor = stats.block_vm.get().unwrap();
        let start = Instant::now();
        let id = UInt256::from([0xAB; 32]);
        let first = monitor.begin(u32::MAX, id, start).unwrap();
        let other = monitor
            .begin(1, UInt256::zero(), start + Duration::from_millis(1))
            .unwrap();
        stats.enable_block_vm_monitor();
        let threshold = start + SLOW;
        let before = monitor.sample(threshold - Duration::from_nanos(1));
        assert_eq!(before.tracked, 2);
        assert_eq!(before.oldest_ms, 29_999);
        assert_eq!((before.oldest_block, before.oldest_txid), (None, None));
        let at = monitor.sample(threshold);
        assert_eq!(at.oldest_ms, 30_000);
        assert_eq!(at.oldest_block, Some(u32::MAX));
        assert_eq!(at.oldest_txid, Some(format!("0x{}", "ab".repeat(32))));
        assert_eq!(at.slow_total, 0);
        drop(first);
        let next = monitor.sample(threshold);
        assert_eq!(next.tracked, 1);
        assert_eq!((next.oldest_block, next.oldest_txid), (None, None));
        let later = monitor.sample(threshold + Duration::from_millis(2));
        assert_eq!(later.oldest_ms, 30_001);
        assert_eq!(later.oldest_block, Some(1));
        assert_eq!(later.oldest_txid, Some(UInt256::zero().to_string()));
        drop(other);
        assert_eq!(stats.block_vm_activity(), Some(BlockVmActivity::default()));
    }

    #[test]
    fn slow_completion_releases_only_its_slot_and_counts_once() {
        let monitor = Monitor::new();
        let now = Instant::now();
        let first = monitor
            .begin(7, UInt256::from([1; 32]), now - SLOW)
            .unwrap();
        let still_active = monitor.begin(7, UInt256::from([2; 32]), now).unwrap();
        drop(first);
        let sample = monitor.sample(now);
        assert_eq!(sample.tracked, 1);
        assert_eq!(sample.slow_total, 1);
        assert!(sample.oldest_txid.is_none());
        drop(still_active);
        assert_eq!(
            monitor.sample(now),
            BlockVmActivity {
                slow_total: 1,
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn full_monitor_does_not_prevent_a_real_canonical_block_from_persisting() {
        let settings = ProtocolSettings::testnet();
        let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
        let recipient = UInt160::from_bytes(&[0x24; 20]).unwrap();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let stats = system.execution_stats();
        stats.enable_block_vm_monitor();
        let monitor = stats.block_vm.get().unwrap();
        let active: Vec<_> = (0..SLOTS)
            .map(|_| monitor.begin(1, UInt256::zero(), Instant::now()).unwrap())
            .collect();
        let block = super::super::tests::transfer_block(&system, sender, recipient, 1_000, sender);
        let receipts = system
            .persist_block_with_receipts_and_execution_mode(block, crate::ExecutionMode::Canonical)
            .unwrap();
        assert_eq!(receipts[1].vm_state, VmState::HALT);
        assert_eq!(system.current_block_index(), 1);
        assert_eq!(
            GasToken::new()
                .balance_of_snapshot(&system.store_cache(), &recipient)
                .unwrap(),
            1_000.into()
        );
        let duties = stats.block_vm_activity().unwrap();
        assert_eq!(duties.tracked, SLOTS);
        assert_eq!(duties.untracked_total, 1);
        drop(active);
        assert_eq!(stats.block_vm_activity().unwrap().tracked, 0);
        system.shutdown().await.unwrap();
    }
}
