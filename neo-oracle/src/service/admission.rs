//! Local admission feedback for the host's own Oracle response submissions.
use crate::service::OracleProgress;
use neo_primitives::{UInt256, VerifyResult};
use neo_protocol::chain_events::RelayOutcome;
use neo_protocol::payloads::Transaction;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const CAPACITY: usize = 1024;
// Keep a small window of already signed responses. Dropped host replies
// never trigger a retry, and no response can be resubmitted more than once.
const RETAINED: usize = 64;
const RETENTION: Duration = Duration::from_secs(30);
const PER_SCAN: usize = 4;

struct Pending {
    tx: Transaction,
    queued: Instant,
    retry: bool,
}

pub(crate) struct Admissions {
    incoming: mpsc::Receiver<RelayOutcome>,
    admitted: u64,
    already_known: u64,
    not_admitted: u64,
    last_rejection: Option<&'static str>,
    waiting: HashMap<UInt256, Pending>,
    retries_queued: u64,
}

impl Admissions {
    pub(crate) fn channel() -> (mpsc::Sender<RelayOutcome>, Self) {
        let (tx, incoming) = mpsc::channel(CAPACITY);
        (
            tx,
            Self {
                incoming,
                admitted: 0,
                already_known: 0,
                not_admitted: 0,
                last_rejection: None,
                waiting: HashMap::new(),
                retries_queued: 0,
            },
        )
    }

    fn received(&self) -> u64 {
        self.admitted + self.already_known + self.not_admitted
    }

    pub(super) fn remember(&mut self, tx: Transaction) {
        if self.waiting.len() < RETAINED
            && let Ok(hash) = tx.try_hash()
        {
            self.waiting.entry(hash).or_insert_with(|| Pending {
                tx,
                queued: Instant::now(),
                retry: false,
            });
        }
    }

    pub(super) fn retried(&mut self) {
        self.retries_queued += 1;
    }

    pub(super) fn clear_retries(&mut self) {
        self.waiting.clear();
    }

    pub(super) fn take_retries(&mut self, queued: u64) -> Vec<Transaction> {
        self.drain(queued);
        self.collect_retries(Instant::now())
    }

    fn collect_retries(&mut self, now: Instant) -> Vec<Transaction> {
        self.waiting
            .retain(|_, entry| now.saturating_duration_since(entry.queued) < RETENTION);
        self.waiting
            .extract_if(|_, entry| entry.retry)
            .take(PER_SCAN)
            .map(|(_, entry)| entry.tx)
            .collect()
    }

    fn drain(&mut self, queued: u64) {
        // The ledger never blocks on telemetry. A late or dropped reply stays
        // unconfirmed. Never account a concurrent submission before its enqueue.
        let pending = queued.saturating_sub(self.received());
        for _ in 0..pending.min(CAPACITY as u64) {
            let Ok(reply) = self.incoming.try_recv() else {
                break;
            };
            if reply.result == VerifyResult::LocalFailure {
                if let Some(entry) = self.waiting.get_mut(&reply.hash) {
                    entry.retry = true;
                }
            } else {
                self.waiting.remove(&reply.hash);
            }
            match reply.result {
                VerifyResult::Succeed => self.admitted += 1,
                VerifyResult::AlreadyExists | VerifyResult::AlreadyInPool => {
                    self.already_known += 1;
                }
                result => {
                    self.not_admitted += 1;
                    self.last_rejection = Some(result.as_str());
                }
            }
        }
    }

    pub(super) fn snapshot(&mut self, mut report: OracleProgress) -> OracleProgress {
        self.drain(report.relay_queued);
        report.admitted = self.admitted;
        report.already_known = self.already_known;
        report.not_admitted = self.not_admitted;
        report.last_rejection = self.last_rejection;
        report.retries_queued = self.retries_queued;
        report.unconfirmed = report.relay_queued.saturating_sub(self.received());
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::{InventoryType, UInt256};

    #[test]
    fn bound_retention_and_work_even_if_every_admission_times_out() {
        let (sender, mut admissions) = Admissions::channel();
        for nonce in 0..=RETAINED {
            let mut tx = Transaction::new();
            tx.set_nonce(nonce as u32);
            let hash = tx.try_hash().unwrap();
            admissions.remember(tx);
            sender
                .try_send(RelayOutcome {
                    inventory_type: InventoryType::Transaction,
                    hash,
                    block_index: None,
                    result: VerifyResult::LocalFailure,
                })
                .unwrap();
        }
        let queued = RETAINED as u64 + 1;
        assert_eq!(admissions.waiting.len(), RETAINED);
        let mut seen = std::collections::HashSet::new();
        loop {
            let batch = admissions.take_retries(queued);
            if batch.is_empty() {
                break;
            }
            assert!(batch.len() <= PER_SCAN);
            for tx in batch {
                assert!((tx.nonce() as usize) < RETAINED);
                assert!(seen.insert(tx.nonce()));
            }
        }
        assert_eq!(seen.len(), RETAINED);
        assert_eq!(admissions.not_admitted, queued);
    }

    #[test]
    fn retry_window_is_exclusive_and_stop_discards_ready_work() {
        let (_, mut admissions) = Admissions::channel();
        let now = Instant::now();
        let tx = Transaction::new();
        let hash = tx.try_hash().unwrap();
        for (age, stop, expected) in [
            (RETENTION - Duration::from_nanos(1), false, 1),
            (RETENTION, false, 0),
            (RETENTION + Duration::from_nanos(1), false, 0),
            (Duration::ZERO, true, 0),
        ] {
            admissions.remember(tx.clone());
            let entry = admissions.waiting.get_mut(&hash).unwrap();
            entry.queued = now;
            entry.retry = true;
            if stop {
                admissions.clear_retries();
            }
            assert_eq!(admissions.collect_retries(now + age).len(), expected);
            assert!(admissions.waiting.is_empty());
        }
    }

    #[test]
    fn count_each_local_verdict_once_and_keep_missing_replies_unconfirmed() {
        let (tx, mut admissions) = Admissions::channel();
        let submit = |result| {
            tx.try_send(RelayOutcome {
                inventory_type: InventoryType::Transaction,
                hash: UInt256::default(),
                block_index: None,
                result,
            })
            .unwrap();
        };
        submit(VerifyResult::Succeed);
        assert_eq!(admissions.snapshot(OracleProgress::default()).admitted, 0);
        let report = OracleProgress {
            relay_queued: 5,
            relay_errors: 1,
            ..Default::default()
        };
        let first = admissions.snapshot(report);
        assert_eq!(first.last_rejection, None);
        assert_eq!((first.admitted, first.unconfirmed), (1, 4));
        submit(VerifyResult::AlreadyExists);
        submit(VerifyResult::AlreadyInPool);
        submit(VerifyResult::PolicyFail);
        drop(tx);
        for _ in 0..2 {
            let later = admissions.snapshot(report);
            assert_eq!((later.admitted, later.already_known), (1, 2));
            assert_eq!((later.not_admitted, later.unconfirmed), (1, 1));
            assert_eq!(later.last_rejection, Some("PolicyFail"));
            assert_eq!(later.relay_errors, 1);
        }
    }
}
