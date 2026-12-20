//! Fixed, model-free admission-anomaly rule.
//!
//! The node reports every admission verdict of a relayed transaction to the
//! runtime (`MempoolHost::observe_admissions`). The mempool verifies the
//! witnesses of a transaction before any state-dependent check, so a refusal
//! named by [`is_sender_authorized_failure`] means the sender authorized the
//! transaction and the node spent a signature verification on it without being
//! able to pool it. One sender producing such refusals in bursts is flooding
//! the admission path or is being replayed by somebody else; either way the
//! runtime records it as evidence and, only when the operator enabled effects,
//! excludes that sender's pooled transactions from this node's own proposals
//! for one bounded episode.
//!
//! The rule depends on nothing but `(sender, transaction hash, verdict,
//! time)`, so the same feed reproduces the same findings.

use std::collections::{HashMap, HashSet, VecDeque};

/// `trigger` value of the records this rule produces.
pub const SENDER_ADMISSION_BURST_TRIGGER: &str = "sender_admission_burst";

/// Distinct senders tracked at once; the longest-tracked one is forgotten.
const MAX_TRACKED_SENDERS: usize = 1_024;
/// Transaction hashes remembered for replay suppression, oldest evicted first.
const MAX_REMEMBERED_HASHES: usize = 4_096;
/// Failing hashes attached to a finding as samples.
const MAX_SAMPLE_HASHES: usize = 8;
/// Findings produced across every sender inside one window. A sender flood
/// must not be able to push all other evidence out of the bounded queue.
const MAX_FINDINGS_PER_WINDOW: usize = 16;

/// Whether `verdict` refused a transaction after its witnesses verified.
///
/// Everything a sender did not authorize (`InvalidSignature`, `InvalidScript`,
/// `OverSize`, ...) is excluded: it says nothing about the sender, and the
/// cheapest way to produce it is to sign with a throwaway key. `PolicyFail`
/// is excluded as well, because the per-sender pool cap reports it for a
/// sender whose transactions are all admissible.
#[must_use]
pub fn is_sender_authorized_failure(verdict: &str) -> bool {
    matches!(
        verdict,
        "Expired" | "NotYetValid" | "InsufficientFunds" | "HasConflicts" | "InvalidAttribute"
    )
}

/// One sender that reached the burst threshold inside one window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderBurst {
    /// Account that signed the refused transactions.
    pub sender: String,
    /// Distinct refused transactions; equals the detector threshold.
    pub distinct_failures: usize,
    /// First refused hashes of the window, for correlation only.
    pub sample_transaction_hashes: Vec<String>,
}

#[derive(Debug)]
struct SenderWindow {
    started_at_unix_ms: u64,
    failures: usize,
    sample: Vec<String>,
}

/// Bounded per-sender counter over tumbling windows.
///
/// Every method is O(1), allocates only for a sender or hash seen for the
/// first time, and holds at most `MAX_TRACKED_SENDERS` counters and
/// `MAX_REMEMBERED_HASHES` hashes, so it is safe to feed from the mempool
/// lock.
#[derive(Debug)]
pub struct SenderBurstDetector {
    window_ms: u64,
    threshold: usize,
    senders: HashMap<String, SenderWindow>,
    sender_order: VecDeque<String>,
    remembered: HashSet<String>,
    remembered_order: VecDeque<String>,
    findings_in_window: usize,
    findings_window_started_at_unix_ms: u64,
}

impl SenderBurstDetector {
    /// Creates a detector that fires on `threshold` distinct authorized
    /// failures of one sender within `window_ms`. A `threshold` of zero
    /// disables it; a `window_ms` of zero is read as one millisecond.
    #[must_use]
    pub fn new(window_ms: u64, threshold: usize) -> Self {
        Self {
            window_ms: window_ms.max(1),
            threshold,
            senders: HashMap::new(),
            sender_order: VecDeque::new(),
            remembered: HashSet::new(),
            remembered_order: VecDeque::new(),
            findings_in_window: 0,
            findings_window_started_at_unix_ms: 0,
        }
    }

    /// Reports one admission verdict for `transaction_hash` and returns a
    /// finding when the sender's window just reached the threshold.
    ///
    /// A window yields at most one finding: the counter restarts when the
    /// finding is produced. At most `MAX_FINDINGS_PER_WINDOW` findings are
    /// produced across all senders inside one window; a sender past that budget
    /// is counted again from the next verdict without a finding.
    pub fn record(
        &mut self,
        sender: &str,
        transaction_hash: &str,
        verdict: &str,
        now_unix_ms: u64,
    ) -> Option<SenderBurst> {
        if self.threshold == 0
            || sender.is_empty()
            || sender.len() > 128
            || !is_sender_authorized_failure(verdict)
            || !self.remember(transaction_hash)
        {
            return None;
        }
        if !self.senders.contains_key(sender) {
            while self.senders.len() >= MAX_TRACKED_SENDERS
                && let Some(evicted) = self.sender_order.pop_front()
            {
                self.senders.remove(&evicted);
            }
            self.sender_order.push_back(sender.to_owned());
            self.senders.insert(
                sender.to_owned(),
                SenderWindow {
                    started_at_unix_ms: now_unix_ms,
                    failures: 0,
                    sample: Vec::new(),
                },
            );
        }
        let window = self.senders.get_mut(sender)?;
        if now_unix_ms.saturating_sub(window.started_at_unix_ms) >= self.window_ms {
            window.started_at_unix_ms = now_unix_ms;
            window.failures = 0;
            window.sample.clear();
        }
        window.failures = window.failures.saturating_add(1);
        if window.sample.len() < MAX_SAMPLE_HASHES {
            window.sample.push(transaction_hash.to_owned());
        }
        if window.failures < self.threshold {
            return None;
        }
        if now_unix_ms.saturating_sub(self.findings_window_started_at_unix_ms) >= self.window_ms {
            self.findings_window_started_at_unix_ms = now_unix_ms;
            self.findings_in_window = 0;
        }
        window.started_at_unix_ms = now_unix_ms;
        window.failures = 0;
        let sample = std::mem::take(&mut window.sample);
        if self.findings_in_window >= MAX_FINDINGS_PER_WINDOW {
            return None;
        }
        self.findings_in_window += 1;
        Some(SenderBurst {
            sender: sender.to_owned(),
            distinct_failures: self.threshold,
            sample_transaction_hashes: sample,
        })
    }

    /// Returns `false` when `transaction_hash` was already reported, so a
    /// transaction relayed to the node more than once counts once.
    fn remember(&mut self, transaction_hash: &str) -> bool {
        if transaction_hash.is_empty() || transaction_hash.len() > 128 {
            return false;
        }
        if !self.remembered.insert(transaction_hash.to_owned()) {
            return false;
        }
        self.remembered_order.push_back(transaction_hash.to_owned());
        while self.remembered_order.len() > MAX_REMEMBERED_HASHES
            && let Some(evicted) = self.remembered_order.pop_front()
        {
            self.remembered.remove(&evicted);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(index: usize) -> String {
        format!("{index:064x}")
    }

    /// Feeds `count` distinct failing transactions `first..` of `sender`.
    fn feed(
        detector: &mut SenderBurstDetector,
        sender: &str,
        first: usize,
        count: usize,
        now: u64,
    ) {
        for index in first..first + count {
            let _ = detector.record(sender, &hash(index), "InsufficientFunds", now);
        }
    }

    /// The sender named by `finding`, or `None`.
    fn sender_of(finding: Option<SenderBurst>) -> Option<String> {
        finding.map(|burst| burst.sender)
    }

    #[test]
    fn fires_once_the_sender_reaches_the_threshold() {
        let mut detector = SenderBurstDetector::new(10_000, 3);
        for index in 0..2 {
            assert_eq!(
                detector.record("sender-a", &hash(index), "Expired", 1_000),
                None
            );
        }
        assert_eq!(
            detector.record("sender-a", &hash(2), "NotYetValid", 2_000),
            Some(SenderBurst {
                sender: "sender-a".to_owned(),
                distinct_failures: 3,
                sample_transaction_hashes: vec![hash(0), hash(1), hash(2)],
            })
        );
    }

    #[test]
    fn ignores_verdicts_the_sender_did_not_authorize() {
        let mut detector = SenderBurstDetector::new(10_000, 2);
        for (index, verdict) in [
            "Succeed",
            "InvalidSignature",
            "Invalid",
            "InvalidScript",
            "OverSize",
            "PolicyFail",
            "AlreadyInPool",
            "AlreadyExists",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                detector.record("sender-a", &hash(index), verdict, 1_000),
                None,
                "{verdict}"
            );
        }
        assert_eq!(
            detector.record("sender-a", &hash(20), "HasConflicts", 1_000),
            None
        );
        assert_eq!(
            detector
                .record("sender-a", &hash(21), "InvalidAttribute", 1_000)
                .map(|burst| burst.distinct_failures),
            Some(2)
        );
    }

    #[test]
    fn counts_each_sender_on_its_own() {
        let mut detector = SenderBurstDetector::new(10_000, 3);
        feed(&mut detector, "sender-a", 0, 2, 1_000);
        feed(&mut detector, "sender-b", 10, 2, 1_000);
        assert_eq!(
            sender_of(detector.record("sender-a", &hash(2), "Expired", 1_000)),
            Some("sender-a".to_owned())
        );
        // sender-a's finding left sender-b's window untouched.
        assert_eq!(
            sender_of(detector.record("sender-b", &hash(12), "Expired", 1_000)),
            Some("sender-b".to_owned())
        );
    }

    #[test]
    fn a_window_yields_one_finding_and_then_restarts() {
        let mut detector = SenderBurstDetector::new(10_000, 3);
        feed(&mut detector, "sender-a", 0, 3, 1_000);
        assert_eq!(
            detector.record("sender-a", &hash(3), "Expired", 2_000),
            None
        );
        assert_eq!(
            detector.record("sender-a", &hash(4), "Expired", 3_000),
            None
        );
        assert_eq!(
            detector
                .record("sender-a", &hash(5), "Expired", 4_000)
                .map(|burst| burst.distinct_failures),
            Some(3)
        );
    }

    #[test]
    fn a_relayed_transaction_counts_once() {
        let mut detector = SenderBurstDetector::new(10_000, 3);
        for now in [1_000, 1_100, 1_200, 1_300] {
            assert_eq!(detector.record("sender-a", &hash(0), "Expired", now), None);
        }
        assert_eq!(
            detector.record("sender-a", &hash(1), "Expired", 1_400),
            None
        );
    }

    #[test]
    fn a_new_window_starts_without_the_previous_failures() {
        let mut detector = SenderBurstDetector::new(1_000, 3);
        feed(&mut detector, "sender-a", 0, 2, 1_000);
        assert_eq!(
            detector.record("sender-a", &hash(2), "Expired", 2_000),
            None
        );
    }

    #[test]
    fn a_zero_threshold_disables_the_rule() {
        let mut detector = SenderBurstDetector::new(10_000, 0);
        feed(&mut detector, "sender-a", 0, 10, 1_000);
        assert!(detector.senders.is_empty());
        assert!(detector.remembered.is_empty());
    }

    #[test]
    fn findings_are_capped_per_window_across_senders() {
        let mut detector = SenderBurstDetector::new(1_000, 1);
        for index in 0..MAX_FINDINGS_PER_WINDOW {
            assert!(
                detector
                    .record(&format!("sender-{index}"), &hash(index), "Expired", 1_000)
                    .is_some()
            );
        }
        assert_eq!(
            detector.record("sender-late", &hash(99), "Expired", 1_500),
            None
        );
        assert!(
            detector
                .record("sender-late", &hash(100), "Expired", 2_100)
                .is_some()
        );
    }

    #[test]
    fn rate_limited_burst_clears_sample_hashes_for_subsequent_windows() {
        let mut detector = SenderBurstDetector::new(1_000, 1);
        for index in 0..MAX_FINDINGS_PER_WINDOW {
            assert!(
                detector
                    .record(&format!("sender-{index}"), &hash(index), "Expired", 1_000)
                    .is_some()
            );
        }

        // Suppressed burst in window 1 must not retain hash(99) in `window.sample`.
        assert_eq!(
            detector.record("sender-suppressed", &hash(99), "Expired", 1_500),
            None
        );
        let next = detector
            .record("sender-suppressed", &hash(100), "Expired", 2_100)
            .expect("new window allows finding");
        assert_eq!(next.sample_transaction_hashes, vec![hash(100)]);
    }

    #[test]
    fn findings_sample_at_most_eight_hashes() {
        let mut detector = SenderBurstDetector::new(10_000, 12);
        feed(&mut detector, "sender-a", 0, 11, 1_000);
        let burst = detector
            .record("sender-a", &hash(11), "Expired", 1_000)
            .expect("twelfth refusal reaches the threshold");
        assert_eq!(burst.distinct_failures, 12);
        assert_eq!(burst.sample_transaction_hashes.len(), 8);
        assert_eq!(burst.sample_transaction_hashes[0], hash(0));
        assert_eq!(burst.sample_transaction_hashes[7], hash(7));
    }

    #[test]
    fn tracked_senders_stay_bounded_and_the_state_is_bounded() {
        let mut detector = SenderBurstDetector::new(10_000, 1 << 20);
        for index in 0..1_100 {
            let _ = detector.record(&format!("{index:040x}"), &hash(index), "Expired", 1_000);
        }
        assert_eq!(detector.senders.len(), MAX_TRACKED_SENDERS);
        assert!(detector.senders.contains_key(&format!("{:040x}", 1_099)));
        assert!(!detector.senders.contains_key(&format!("{:040x}", 0)));
        assert!(detector.sender_order.len() <= MAX_TRACKED_SENDERS);
    }

    #[test]
    fn empty_or_oversized_input_is_ignored() {
        let mut detector = SenderBurstDetector::new(10_000, 1);
        assert_eq!(detector.record("", &hash(0), "Expired", 1_000), None);
        assert_eq!(
            detector.record(&"a".repeat(129), &hash(0), "Expired", 1_000),
            None
        );
        assert_eq!(detector.record("sender-a", "", "Expired", 1_000), None);
        assert_eq!(
            detector.record("sender-a", &"0".repeat(129), "Expired", 1_000),
            None
        );
        assert!(detector.senders.is_empty());
        assert!(detector.remembered.is_empty());
    }
}
