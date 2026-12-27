//! Bounded waits for local custom witnesses and disposable application trials.
//! Each class uses a separate set of threads. A slow preview cannot take
//! capacity away from the transaction router or proposal builder.

use neo_primitives::VerifyResult;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

const CAPACITY: usize = 4;
// A descheduled worker can miss a substantial share of the 15 ms budget.
// An inconclusive run after this much dispatch delay is local backpressure.
const MAX_START_DELAY: Duration = Duration::from_millis(2);
const WAITING: u8 = 0;
const STARTED: u8 = 1;
const STARTED_LATE: u8 = 2;
const CANCELLED: u8 = 3;

type Key = (usize, [u8; 32]); // Store identity and digest of the complete signed transaction.
type Verdict = Result<i64, VerifyResult>;
type Task = Box<dyn FnOnce() + Send>;
static WORKERS: OnceLock<Workers> = OnceLock::new();
static TRIALS: OnceLock<Workers> = OnceLock::new();

thread_local! {
    static IN_DISPOSABLE_JOB: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Used by the node panic hook, which runs *before* the unwind boundary.
/// Only jobs on these dedicated threads may discard their entire snapshot
/// and reply. Never use a thread name or a general RPC scope for this test.
#[must_use]
pub fn in_disposable_transaction_job() -> bool {
    cfg!(panic = "unwind")
        && IN_DISPOSABLE_JOB
            .try_with(std::cell::Cell::get)
            .unwrap_or(false)
}

/// A local simulation that produced no usable VM result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialFailure {
    /// There was no stable read view or transaction identity to dispatch.
    Unavailable,
    /// Another trial of these bytes is in flight, or local workers are busy.
    Busy,
    /// The caller's absolute deadline elapsed during work.
    TimedOut,
}

/// Execute a disposable application trial on capacity separate from admission.
///
/// The caller transfers a clean pinned snapshot and must only run local work
/// whose result may be discarded. The closure can outlive this call. Never
/// commit, sign or broadcast from it. Canonical block execution does not use
/// this API or any local deadline.
pub fn run_transaction_trial<T: Send + 'static>(
    tx: &neo_protocol::payloads::Transaction,
    snapshot: neo_storage::persistence::StoreCache,
    deadline: Instant,
    trial: impl FnOnce(&neo_protocol::payloads::Transaction, &neo_storage::persistence::StoreCache) -> T
    + Send
    + 'static,
) -> Result<T, TrialFailure> {
    let (store, _) = snapshot
        .data_cache()
        .immutable_backing_view()
        .ok_or(TrialFailure::Unavailable)?;
    let raw = tx.try_to_bytes().map_err(|_| TrialFailure::Unavailable)?;
    let key = (store, neo_cryptography::Crypto::sha256(&raw));
    let tx = tx.clone();
    let submitted = Instant::now();
    let pool =
        TRIALS.get_or_init(|| Workers::with_name(CAPACITY, "trial", Duration::from_millis(20)));
    pool.dispatch(key, submitted, deadline, move || Ok(trial(&tx, &snapshot)))
        .map_err(|failure| match failure {
            VerifyResult::LocalFailure => TrialFailure::TimedOut,
            _ => TrialFailure::Busy,
        })
}

/// Process-wide capacity for a single class of local work. No transaction identifiers are exposed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct WorkerStatus {
    /// Number of available worker threads, including busy workers.
    pub capacity: usize,
    /// Reserved slots, including jobs that are still finishing after a timeout.
    pub in_flight: usize,
    /// In-flight checks past their caller's deadline.
    pub overdue: usize,
    /// Age past the oldest outstanding deadline, in milliseconds.
    pub oldest_overdue_ms: u64,
    /// Work deferred without a verdict, including duplicate in-flight checks.
    pub deferred_total: u64,
}

/// Original name used by witness-only monitoring clients.
pub type WitnessWorkerStatus = WorkerStatus;

/// Read application trial load without starting any threads.
#[must_use]
pub fn trial_worker_status() -> WorkerStatus {
    TRIALS
        .get()
        .map_or_default(|pool| pool.status(Instant::now()))
}

/// Read witness load without starting any threads.
#[must_use]
pub fn witness_worker_status() -> WorkerStatus {
    WORKERS
        .get()
        .map_or_default(|pool| pool.status(Instant::now()))
}

pub(super) fn verify(
    key: Key,
    deadline: Instant,
    task: impl FnOnce() -> Verdict + Send + 'static,
) -> Verdict {
    let submitted = Instant::now();
    WORKERS
        .get_or_init(|| Workers::new(CAPACITY))
        .run(key, submitted, deadline, task)
}

pub(super) fn watch_overdue(key: Key, deadline: Option<Instant>) -> Option<Weak<()>> {
    WORKERS.get()?.watch_overdue(key, Instant::now(), deadline)
}

struct Slot {
    key: Key,
    deadline: Instant,
    caller: ThreadId,
    start: Arc<AtomicU8>,
    // Allocated only when the caller times out before completion.
    overdue: Option<Arc<()>>,
}

type Slots = Arc<Mutex<Vec<Option<Slot>>>>;
struct Reservation {
    slots: Slots,
    index: usize,
    start: Arc<AtomicU8>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.slots.lock()[self.index] = None;
    }
}

struct Workers {
    senders: Vec<mpsc::SyncSender<Task>>,
    slots: Slots,
    deferred: AtomicU64,
    max_start_delay: Duration,
}

impl Workers {
    fn new(limit: usize) -> Self {
        Self::with_name(limit, "witness", MAX_START_DELAY)
    }

    fn with_name(limit: usize, group: &'static str, max_start_delay: Duration) -> Self {
        let mut senders = Vec::with_capacity(limit);
        for index in 0..limit {
            // A slot is reserved until that particular worker finishes. The
            // channel transfers ownership only, it never queues behind work.
            let (sender, jobs) = mpsc::sync_channel::<Task>(1);
            let worker = std::thread::Builder::new()
                .name(format!("neo-{group}-{index}"))
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    let mut last_error: Option<Instant> = None;
                    while let Ok(job) = jobs.recv() {
                        IN_DISPOSABLE_JOB.set(true);
                        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                        IN_DISPOSABLE_JOB.set(false);
                        if outcome.is_err()
                            && last_error.is_none_or(|time| time.elapsed() >= Duration::from_secs(30))
                        {
                            last_error = Some(Instant::now());
                            // Never print the panic payload or transaction bytes.
                            tracing::error!(target: "neo::ledger", group, index,
                                "local transaction job panicked and was discarded without a verdict");
                        }
                    }
                });
            match worker {
                Ok(_) => senders.push(sender),
                Err(error) => {
                    tracing::error!(target: "neo::ledger", %error, group, "could not start local transaction worker");
                }
            }
        }
        Self {
            slots: Arc::new(Mutex::new((0..senders.len()).map(|_| None).collect())),
            senders,
            deferred: AtomicU64::new(0),
            max_start_delay,
        }
    }

    fn reserve(&self, key: Key, deadline: Instant) -> Option<Reservation> {
        let mut slots = self.slots.lock();
        if slots.iter().flatten().any(|slot| slot.key == key) {
            return None;
        }
        let index = slots.iter().position(Option::is_none)?;
        let start = Arc::new(AtomicU8::new(WAITING));
        slots[index] = Some(Slot {
            start: start.clone(),
            key,
            deadline,
            caller: thread::current().id(),
            overdue: None,
        });
        Some(Reservation {
            start,
            slots: self.slots.clone(),
            index,
        })
    }

    fn watch_overdue(&self, key: Key, now: Instant, deadline: Option<Instant>) -> Option<Weak<()>> {
        // A previous check (including a preflight) can still occupy this
        // slot when the same thread tries admission. Only observe a job
        // that actually started for the requested deadline.
        let caller = thread::current().id();
        let mut slots = self.slots.lock();
        let slot = slots.iter_mut().flatten().find(|slot| {
            slot.key == key
                && slot.caller == caller
                && slot.deadline <= now
                && deadline.is_none_or(|expected| expected == slot.deadline)
                && matches!(slot.start.load(Ordering::Acquire), STARTED | STARTED_LATE)
        })?;
        Some(Arc::downgrade(
            slot.overdue.get_or_insert_with(|| Arc::new(())),
        ))
    }

    fn defer<T>(&self) -> Result<T, VerifyResult> {
        self.deferred.fetch_add(1, Ordering::Relaxed);
        Err(VerifyResult::UnableToVerify)
    }

    fn run(
        &self,
        key: Key,
        submitted: Instant,
        deadline: Instant,
        task: impl FnOnce() -> Verdict + Send + 'static,
    ) -> Verdict {
        self.dispatch(key, submitted, deadline, task)
    }

    fn dispatch<T: Send + 'static>(
        &self,
        key: Key,
        submitted: Instant,
        deadline: Instant,
        task: impl FnOnce() -> Result<T, VerifyResult> + Send + 'static,
    ) -> Result<T, VerifyResult> {
        if Instant::now() >= deadline {
            return self.defer();
        }
        let Some(lease) = self.reserve(key, deadline) else {
            return self.defer();
        };
        let sender = &self.senders[lease.index];
        let (reply, result) = mpsc::sync_channel(1);
        let start = lease.start.clone();
        let max_start_delay = self.max_start_delay;
        let job = move || {
            // The worker releases its slot even on an early return or panic
            // before the caller can observe the reply channel disconnect.
            let reservation = lease;
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let timely = now.saturating_duration_since(submitted) <= max_start_delay;
            // The caller may have stopped waiting between the time check
            // and this handoff. Exactly one side can claim a waiting job.
            let state = if timely { STARTED } else { STARTED_LATE };
            if reservation
                .start
                .compare_exchange(WAITING, state, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            let verdict = task();
            let verdict = if Instant::now() >= deadline
                || matches!(verdict, Err(VerifyResult::LocalFailure))
            {
                Err(if timely {
                    VerifyResult::LocalFailure
                } else {
                    VerifyResult::UnableToVerify
                })
            } else {
                verdict
            };
            // Do not retain a completed slot just because the caller is asleep.
            // A late job has no pool, ledger writer or relay callback to update.
            drop(reservation);
            let _ = reply.send(verdict);
        };
        if sender.try_send(Box::new(job)).is_err() {
            return self.defer();
        }
        match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Err(VerifyResult::UnableToVerify)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.defer()
            }
            Ok(verdict) => verdict,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                match start.compare_exchange(
                    WAITING,
                    CANCELLED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Err(STARTED) => Err(VerifyResult::LocalFailure),
                    _ => self.defer(),
                }
            }
        }
    }

    fn status(&self, now: Instant) -> WorkerStatus {
        let mut status = WorkerStatus {
            capacity: self.senders.len(),
            deferred_total: self.deferred.load(Ordering::Relaxed),
            ..Default::default()
        };
        for slot in self.slots.lock().iter().flatten() {
            status.in_flight += 1;
            if let Some(overdue) = now.checked_duration_since(slot.deadline) {
                status.overdue += 1;
                status.oldest_overdue_ms = status
                    .oldest_overdue_ms
                    .max(u64::try_from(overdue.as_millis()).unwrap_or(u64::MAX));
            }
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: Key = (7, [1; 32]);
    const B: Key = (7, [2; 32]);

    #[test]
    fn only_deadline_bound_pinned_checks_compete_for_local_worker_slots() {
        use super::super::transaction_witness::check_transaction_witness;
        use neo_primitives::WitnessScope;
        use neo_protocol::payloads::{Transaction, signer::Signer, witness::Witness};
        use neo_protocol::protocol_settings::ProtocolSettings;
        use neo_storage::persistence::{Store, StoreCache, providers::memory_store::MemoryStore};
        use neo_storage::{StorageItem, StorageKey};
        use neo_vm::OpCode;

        let settings = ProtocolSettings::default();
        let pinned = || {
            let store = MemoryStore::new();
            // Version zero is intentionally ineligible for a pinned read.
            let mut writer = StoreCache::new_from_snapshot(store.snapshot());
            writer.update(StorageKey::create(-7, 1), StorageItem::from_bytes(vec![0]));
            writer.try_commit().unwrap();
            let cache = StoreCache::new_from_snapshot(store.snapshot());
            assert!(cache.data_cache().detached_pinned_read().is_some());
            (store, cache)
        };
        let (store, mut cache) = pinned();
        let view = cache.data_cache().immutable_backing_view().unwrap();
        let mut tx = Transaction::new();
        let witness = Witness::new_with_scripts(vec![], vec![OpCode::PUSH1.byte()]);
        tx.set_signers(vec![Signer::new(witness.script_hash(), WitnessScope::NONE)]);
        tx.set_witnesses(vec![witness]);
        tx.set_script(vec![OpCode::PUSH1.byte()]);
        tx.set_network_fee(100_000_000);
        tx.set_valid_until_block(42);
        let check = |tx: &Transaction, snapshot: &StoreCache, deadline| {
            let witness = &tx.witnesses()[0];
            check_transaction_witness(
                tx,
                &settings,
                snapshot.data_cache(),
                &witness.script_hash(),
                witness,
                tx.network_fee(),
                deadline,
            )
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let key = (
            view.0,
            neo_cryptography::Crypto::sha256(&tx.try_to_bytes().unwrap()),
        );
        let pool = WORKERS.get_or_init(|| Workers::new(CAPACITY));
        let pending = pool.reserve(key, deadline).unwrap();
        assert_eq!(
            check(&tx, &cache, Some(deadline)),
            Err(VerifyResult::UnableToVerify)
        );
        // Block validation must never wait on a local duplicate. An unrelated
        // store and a different witness on the same unsigned body also proceed.
        let canonical_fee = check(&tx, &cache, None).unwrap();
        let (_other_store, other) = pinned();
        assert_ne!(
            other.data_cache().immutable_backing_view().unwrap().0,
            view.0
        );
        assert_eq!(check(&tx, &other, Some(deadline)), Ok(canonical_fee));
        let mut alternate = tx.clone();
        alternate.set_witnesses(vec![Witness::new_with_scripts(
            vec![OpCode::PUSH1.byte()],
            vec![OpCode::PUSH1.byte()],
        )]);
        assert_eq!(tx.hash(), alternate.hash());
        assert_eq!(
            check(&alternate, &cache, Some(deadline)),
            Err(VerifyResult::Invalid)
        );
        // Both directions of isolation matter. A preview can complete during
        // admission and a blocked preview cannot hold up the same witness.
        let preview = || {
            run_transaction_trial(
                &tx,
                StoreCache::new_from_snapshot(store.snapshot()),
                deadline,
                |tx, _| tx.hash(),
            )
        };
        assert_eq!(preview(), Ok(tx.hash()));
        let trials = TRIALS.get().unwrap();
        let held = trials.reserve(key, deadline).unwrap();
        assert_eq!(preview(), Err(TrialFailure::Busy));
        assert_eq!(trial_worker_status().in_flight, 1);
        drop(pending);
        assert_eq!(check(&tx, &cache, Some(deadline)), Ok(canonical_fee));
        drop(held);
        assert_eq!(trial_worker_status().in_flight, 0);
        let _pending = pool.reserve(key, deadline).unwrap();
        cache.update(StorageKey::create(-7, 1), StorageItem::from_bytes(vec![1]));
        assert!(cache.data_cache().detached_pinned_read().is_none());
        assert_eq!(check(&tx, &cache, Some(deadline)), Ok(canonical_fee));
    }

    #[test]
    fn late_work_keeps_its_own_slot_without_blocking_or_completing_another_check() {
        let pool = Workers::new(2);
        let (release, wait) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_millis(250);
        // Use a controlled stand-in for a slow host operation. A late success
        // cannot approve anything, even after another check has been started.
        let result = pool.run(A, deadline, deadline, move || {
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            done.send(()).unwrap();
            Ok(99)
        });
        assert_eq!(result, Err(VerifyResult::LocalFailure));
        let marker = pool.watch_overdue(A, deadline, Some(deadline)).unwrap();
        assert_eq!(marker.strong_count(), 1);
        assert!(
            pool.watch_overdue(A, deadline - Duration::from_millis(1), None)
                .is_none()
        );
        assert!(pool.watch_overdue(B, deadline, None).is_none());
        thread::scope(|scope| {
            scope.spawn(|| assert!(pool.watch_overdue(A, deadline, None).is_none()));
        });
        let stalled = pool.status(deadline + Duration::from_millis(20));
        assert_eq!(
            (
                stalled.in_flight,
                stalled.overdue,
                stalled.oldest_overdue_ms
            ),
            (1, 1, 20)
        );
        let later = Instant::now() + Duration::from_secs(2);
        let duplicate = pool.run(A, later, later, || panic!("no duplicate allowed"));
        assert_eq!(duplicate, Err(VerifyResult::UnableToVerify));
        assert_eq!(pool.run(B, later, later, || Ok(3)), Ok(3));
        assert_eq!(pool.status(Instant::now()).deferred_total, 1);
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(2)).unwrap();
        while pool.status(Instant::now()).in_flight != 0 {
            assert!(
                Instant::now() < later,
                "completed check did not return its slot"
            );
            std::thread::yield_now();
        }
        let next = pool.reserve(A, later).unwrap();
        assert_eq!(marker.strong_count(), 0);
        assert!(pool.watch_overdue(A, later, Some(later)).is_none());
        next.start.store(STARTED, Ordering::Release);
        assert_eq!(
            pool.watch_overdue(A, later, Some(later))
                .unwrap()
                .strong_count(),
            1
        );
        drop(next);
        assert_eq!(pool.run(A, later, later, || Ok(5)), Ok(5));
    }

    #[test]
    fn timeout_closes_the_start_gate_for_an_unclaimed_job() {
        let pool = Workers::new(1);
        let (release, wait) = mpsc::channel();
        let (ready, entered) = mpsc::channel();
        // Keep the receiver from taking its slot until the caller has left.
        // This exercises the start gate without suspending the host scheduler.
        pool.senders[0]
            .send(Box::new(move || {
                ready.send(()).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(5));
            }))
            .unwrap();
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_millis(100);
        let (ran, task_ran) = mpsc::channel();
        assert_eq!(
            pool.run(A, deadline, deadline, move || {
                ran.send(()).unwrap();
                Ok(1)
            }),
            Err(VerifyResult::UnableToVerify)
        );
        let gate = pool.slots.lock()[0].as_ref().unwrap().start.clone();
        assert_ne!(
            gate.load(Ordering::Acquire),
            WAITING,
            "caller left the job startable"
        );
        assert!(pool.watch_overdue(A, deadline, Some(deadline)).is_none());
        release.send(()).unwrap();
        assert_eq!(
            task_ran.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(pool.status(Instant::now()).in_flight, 0);
    }

    #[test]
    fn a_late_worker_is_watchable_only_for_the_attempt_that_started_it() {
        let pool = Workers::new(1);
        let (release, wait) = mpsc::channel();
        let submitted = Instant::now() - 2 * MAX_START_DELAY;
        let deadline = Instant::now() + Duration::from_millis(250);
        let result = pool.run(A, submitted, deadline, move || {
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(1)
        });
        assert_eq!(result, Err(VerifyResult::UnableToVerify));
        let retry = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            pool.run(A, retry, retry, || unreachable!()),
            Err(VerifyResult::UnableToVerify)
        );
        assert!(pool.watch_overdue(A, retry, Some(retry)).is_none());
        let active = pool.watch_overdue(A, retry, Some(deadline)).unwrap();
        assert_eq!(active.strong_count(), 1);
        release.send(()).unwrap();
        while active.strong_count() != 0 {
            assert!(Instant::now() < retry);
            thread::yield_now();
        }
    }

    #[test]
    fn capacity_pressure_and_late_dispatch_do_not_blame_a_witness() {
        let pool = Workers::new(1);
        let deadline = Instant::now() + Duration::from_secs(3);
        let lease = pool.reserve(A, deadline).unwrap();
        let result = pool.run(B, deadline, deadline, || unreachable!());
        assert_eq!(result, Err(VerifyResult::UnableToVerify));
        drop(lease);
        let missed = Instant::now();
        assert_eq!(
            pool.run(A, missed, missed, || unreachable!()),
            Err(VerifyResult::UnableToVerify)
        );
        let submitted = Instant::now() - 2 * MAX_START_DELAY;
        assert_eq!(
            pool.run(A, submitted, deadline, || Err(VerifyResult::LocalFailure)),
            Err(VerifyResult::UnableToVerify)
        );
        assert_eq!(pool.run(A, submitted, deadline, || Ok(8)), Ok(8));
        assert_eq!(
            pool.run(B, deadline, deadline, || Err(VerifyResult::Invalid)),
            Err(VerifyResult::Invalid)
        );
        assert_eq!(pool.status(Instant::now()).deferred_total, 3);
    }

    #[test]
    fn worker_failure_does_not_consume_capacity_or_return_a_verdict() {
        let pool = Workers::new(1);
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            pool.run(A, deadline, deadline, || panic!("test worker exited")),
            Err(VerifyResult::UnableToVerify)
        );
        assert_eq!(pool.run(B, deadline, deadline, || Ok(4)), Ok(4));
        assert_eq!(pool.status(Instant::now()).in_flight, 0);
    }
}
