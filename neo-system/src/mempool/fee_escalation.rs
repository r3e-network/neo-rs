//! Rolling per-sender micro-fee-escalation and replacement-churn detector.
//!
//! Catches low-cost mempool sorting/thrashing DoS patterns where an attacker
//! repeatedly submits transactions with tiny incremental fee bumps (either as
//! a sparse-chain staircase when blocks are uncrowded or via `Conflicts` RBF
//! replacements where only one fee is ever settled).
//!
//! **Anti-spoofing invariant:** Callers MUST invoke
//! [`FeeEscalationDetector::record_verified_admission`] only *after* witness
//! signature and state-dependent verification succeed, preventing unauthenticated
//! peers from framing a victim sender address with invalid signatures.

use neo_primitives::UInt160;
use rustc_hash::FxHashMap;
use std::collections::VecDeque;

/// Rolling window duration for fee-escalation and replacement-churn detection (60s).
pub const FEE_ESCALATION_WINDOW_MS: u64 = 60_000;
/// Micro-bump staircase steps inside [`FEE_ESCALATION_WINDOW_MS`] that flag a sender.
pub const MICRO_BUMP_STRIKE_THRESHOLD: u32 = 8;
/// Micro-RBF conflict replacements inside [`FEE_ESCALATION_WINDOW_MS`] that flag a sender.
pub const MICRO_CONFLICT_REPLACEMENT_THRESHOLD: u32 = 4;
/// Maximum tracked sender windows kept in memory.
const MAX_TRACKED_SENDERS: usize = 2_048;
/// Maximum pending offending senders queued for AI perception drain.
const MAX_PENDING_OFFENDERS: usize = 64;

#[derive(Debug, Clone, Copy)]
struct SenderFeeWindow {
    window_start_ms: u64,
    last_seen_ms: u64,
    prev_network_fee: i64,
    prev_fee_per_byte: i64,
    micro_bump_steps: u32,
    micro_conflict_replacements: u32,
}

/// Bounded detector tracking monotonic micro-fee bumps and micro-RBF replacements.
#[derive(Debug, Default)]
pub struct FeeEscalationDetector {
    senders: FxHashMap<UInt160, SenderFeeWindow>,
    micro_bump_steps_total: u64,
    conflict_replacements_total: u64,
    pending_offending_senders: VecDeque<UInt160>,
}

impl FeeEscalationDetector {
    /// Creates an empty detector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a *fully verified* mempool admission for `sender`.
    ///
    /// Returns `true` when this admission crossed the sender's rolling
    /// micro-bump or micro-RBF threshold and queued `sender` as an offender.
    pub fn record_verified_admission(
        &mut self,
        sender: UInt160,
        network_fee: i64,
        fee_per_byte: i64,
        replaced_conflict_fee: Option<i64>,
        now_ms: u64,
    ) -> bool {
        let cutoff = now_ms.saturating_sub(FEE_ESCALATION_WINDOW_MS);
        if !self.senders.contains_key(&sender) && self.senders.len() >= MAX_TRACKED_SENDERS {
            self.senders.retain(|_, w| w.last_seen_ms > cutoff);
            if self.senders.len() >= MAX_TRACKED_SENDERS
                && let Some(oldest) = self
                    .senders
                    .iter()
                    .min_by_key(|(_, w)| w.last_seen_ms)
                    .map(|(k, _)| *k)
            {
                self.senders.remove(&oldest);
            }
        }

        let entry = self.senders.entry(sender).or_insert(SenderFeeWindow {
            window_start_ms: now_ms,
            last_seen_ms: now_ms,
            prev_network_fee: network_fee,
            prev_fee_per_byte: fee_per_byte,
            micro_bump_steps: 0,
            micro_conflict_replacements: 0,
        });

        // Reset stale rolling window.
        if now_ms.saturating_sub(entry.window_start_ms) >= FEE_ESCALATION_WINDOW_MS {
            *entry = SenderFeeWindow {
                window_start_ms: now_ms,
                last_seen_ms: now_ms,
                prev_network_fee: network_fee,
                prev_fee_per_byte: fee_per_byte,
                micro_bump_steps: 0,
                micro_conflict_replacements: 0,
            };
            return false;
        }

        let prev_nf = entry.prev_network_fee;
        let prev_fpb = entry.prev_fee_per_byte;
        entry.last_seen_ms = now_ms;
        entry.prev_network_fee = network_fee;
        entry.prev_fee_per_byte = fee_per_byte;

        // Equal-fee batch exemption: legitimate uniform-fee payouts must not trigger strikes.
        if network_fee == prev_nf && fee_per_byte == prev_fpb && replaced_conflict_fee.is_none() {
            return false;
        }

        let is_micro_nf_bump = network_fee > prev_nf
            && i128::from(network_fee - prev_nf).saturating_mul(10)
                < i128::from(prev_nf.max(10_000));
        let is_micro_fpb_bump = fee_per_byte > prev_fpb
            && i128::from(fee_per_byte - prev_fpb).saturating_mul(10)
                < i128::from(prev_fpb.max(100));

        if is_micro_nf_bump || is_micro_fpb_bump {
            entry.micro_bump_steps = entry.micro_bump_steps.saturating_add(1);
            self.micro_bump_steps_total = self.micro_bump_steps_total.saturating_add(1);
        }

        if let Some(conflict_fee) = replaced_conflict_fee {
            self.conflict_replacements_total = self.conflict_replacements_total.saturating_add(1);
            let delta = network_fee.saturating_sub(conflict_fee);
            if i128::from(delta).saturating_mul(10) < i128::from(conflict_fee.max(10_000)) {
                entry.micro_conflict_replacements =
                    entry.micro_conflict_replacements.saturating_add(1);
                self.micro_bump_steps_total = self.micro_bump_steps_total.saturating_add(1);
            }
        }

        if entry.micro_bump_steps >= MICRO_BUMP_STRIKE_THRESHOLD
            || entry.micro_conflict_replacements >= MICRO_CONFLICT_REPLACEMENT_THRESHOLD
        {
            entry.micro_bump_steps = 0;
            entry.micro_conflict_replacements = 0;
            entry.window_start_ms = now_ms;
            if self.pending_offending_senders.len() < MAX_PENDING_OFFENDERS
                && !self.pending_offending_senders.contains(&sender)
            {
                self.pending_offending_senders.push_back(sender);
            }
            return true;
        }
        false
    }

    /// Drains all senders flagged since the previous poll.
    pub fn drain_offending_senders(&mut self) -> Vec<UInt160> {
        self.pending_offending_senders.drain(..).collect()
    }

    /// Returns cumulative `(micro_bump_steps_total, conflict_replacements_total)`.
    #[must_use]
    pub const fn totals(&self) -> (u64, u64) {
        (
            self.micro_bump_steps_total,
            self.conflict_replacements_total,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_fee_batch_never_triggers_escalation() {
        let mut det = FeeEscalationDetector::new();
        let sender = UInt160::from([0x11; 20]);
        for i in 0..30 {
            assert!(!det.record_verified_admission(sender, 500_000, 1_000, None, 1_000 + i * 100));
        }
        assert_eq!(det.totals(), (0, 0));
        assert!(det.drain_offending_senders().is_empty());
    }

    #[test]
    fn micro_bump_staircase_and_micro_rbf_flag_sender() {
        let mut det = FeeEscalationDetector::new();
        let s1 = UInt160::from([0x22; 20]);
        let mut flagged = false;
        // 1 initial + 8 tiny +1 datoshi bumps.
        for i in 0..=8 {
            if det.record_verified_admission(s1, 500_000 + i, 1_000, None, 1_000 + (i as u64) * 50)
            {
                flagged = true;
            }
        }
        assert!(flagged);
        assert_eq!(det.drain_offending_senders(), vec![s1]);

        let s2 = UInt160::from([0x33; 20]);
        let mut rbf_flagged = false;
        // 4 micro-RBF conflict replacements (+100 datoshi on 500_000 = 0.02% < 10%).
        for i in 0..4 {
            let old = 500_000 + i * 100;
            let new = old + 100;
            if det.record_verified_admission(
                s2,
                new,
                1_000,
                Some(old),
                2_000 + (i as u64) * 100,
            ) {
                rbf_flagged = true;
            }
        }
        assert!(rbf_flagged);
        assert_eq!(det.drain_offending_senders(), vec![s2]);
    }
}
