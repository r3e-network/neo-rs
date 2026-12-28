//! Per-node progress for bootstrap and subsequent peer catch-up.
//!
//! Counters belong to one phase. A downloaded archive does not mean the
//! node is ready, and bytes, rows and heights never share a denominator.
mod blocks;
mod display;
pub(super) use blocks::BlockProgress;
mod status;
pub(crate) use status::read_status;

use neo_system::NeoSystem;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SyncKind {
    FastSync,
    NcspV2,
    NcspV3,
    NcspV4,
    Acc,
    Neofs,
    StateBundle,
    NeofsSnapshot,
    StateSidecar,
    P2p,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Resolving,
    CheckingCache,
    Cached,
    Downloading,
    VerifyingDownload,
    Extracting,
    VerifyingSignature,
    VerifyingPolicy,
    VerifyingProof,
    CheckingReferences,
    RestoringLedger,
    RestoringState,
    RestoringLogs,
    RestoringTokens,
    RestoringReads,
    CheckingLedger,
    CheckingIndexes,
    BuildingTrie,
    VerifyingState,
    ScanningPrefix,
    Replaying,
    Flushing,
    Connecting,
    CatchingUp,
    Following,
    Completed,
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Unit {
    Bytes,
    Blocks,
    Rows,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Completed,
    Failed,
    Stopped,
}

enum Outcome {
    Completed,
    Failed,
    Stopped(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Download {
    done: u64,
    total: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProgressEvent {
    schema: String,
    network: u32,
    pub(crate) kind: SyncKind,
    pub(crate) phase: Phase,
    state: State,
    pub(crate) unit: Option<Unit>,
    pub(crate) done: u64,
    pub(crate) total: Option<u64>,
    pub(crate) target_height: Option<u32>,
    percent: Option<f64>,
    rate_per_second: Option<f64>,
    eta_seconds: Option<u64>,
    elapsed_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unchanged_seconds: Option<u64>,
    updated_at_unix: u64,
    download: Option<Download>,
}

const SCHEMA: &str = "neo-rs.sync.progress.v1";
const QUIET: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct Live {
    event: ProgressEvent,
    started: Instant,
    baseline: (Instant, u64),
    changed: Instant,
    last_log: Option<Instant>,
    last_file: Option<Instant>,
    active: bool,
    #[cfg(test)]
    events: Vec<ProgressEvent>,
}

impl Live {
    fn new(network: u32, now: Instant) -> Self {
        Self {
            event: ProgressEvent {
                schema: SCHEMA.into(),
                network,
                kind: SyncKind::FastSync,
                phase: Phase::Resolving,
                state: State::Running,
                unit: None,
                done: 0,
                total: None,
                target_height: None,
                percent: None,
                rate_per_second: None,
                eta_seconds: None,
                elapsed_seconds: 0,
                unchanged_seconds: None,
                updated_at_unix: 0,
                download: None,
            },
            started: now,
            baseline: (now, 0),
            changed: now,
            last_log: None,
            last_file: None,
            active: false,
            #[cfg(test)]
            events: Vec::new(),
        }
    }

    fn set(
        &mut self,
        now: Instant,
        phase: Phase,
        unit: Option<Unit>,
        done: u64,
        total: Option<u64>,
    ) {
        let event = &mut self.event;
        let total = total.filter(|&t| t != 0 && t >= done);
        let phase_changed = !self.active || phase != event.phase;
        if phase_changed {
            self.started = now;
        }
        if phase_changed
            || unit != event.unit
            || done < event.done
            || (unit == Some(Unit::Bytes) && total != event.total)
        {
            self.baseline = (now, done);
            self.last_log = None;
            self.last_file = None;
            self.changed = now;
        } else if done != event.done {
            // A pause can outlast the download or replay that preceded it.
            // Resume with a fresh baseline instead of carrying a stale ETA.
            if now.saturating_duration_since(self.changed) >= QUIET {
                self.baseline = (now, done);
            }
            self.changed = now;
        }
        if total == Some(done) && event.total != Some(event.done) {
            self.last_log = None;
        }
        self.active = true;
        event.phase = phase;
        event.state = State::Running;
        event.unit = unit;
        event.done = done;
        event.total = total;
        if phase == Phase::Downloading && unit == Some(Unit::Bytes) {
            event.download = Some(Download { done, total });
        }
    }

    fn observe_peers(
        &mut self,
        now: Instant,
        height: u32,
        headers: u32,
        peer_tip: u32,
        connected: bool,
    ) {
        let target = headers.max(peer_tip);
        let phase = if target > height {
            Phase::CatchingUp
        } else if connected {
            Phase::Following
        } else {
            Phase::Connecting
        };
        self.event.kind = SyncKind::P2p;
        self.event.target_height = (target > height).then_some(target);
        self.set(
            now,
            phase,
            Some(Unit::Blocks),
            u64::from(height),
            self.event.target_height.map(u64::from),
        );
    }

    fn sample(&self, now: Instant) -> ProgressEvent {
        let mut event = self.event.clone();
        event.elapsed_seconds = now.saturating_duration_since(self.started).as_secs();
        event.percent = event.total.map(|total| {
            if event.done == total {
                100.0
            } else {
                ((event.done as u128 * 10_000 / total as u128) as f64) / 100.0
            }
        });
        let quiet = now.saturating_duration_since(self.changed);
        if quiet >= QUIET
            && event.state == State::Running
            && event.unit.is_some()
            && event.total != Some(event.done)
            && !matches!(event.phase, Phase::Following | Phase::Connecting)
        {
            event.unchanged_seconds = Some(quiet.as_secs());
        }
        let elapsed = now.saturating_duration_since(self.baseline.0);
        let delta = event.done.saturating_sub(self.baseline.1);
        if event.state == State::Running
            && elapsed >= Duration::from_secs(1)
            && delta > 0
            && quiet < QUIET
            && !matches!(event.phase, Phase::Following | Phase::Connecting)
        {
            let rate = delta as f64 / elapsed.as_secs_f64();
            event.rate_per_second = Some(rate);
            if let Some(total) = event.total.filter(|&t| t > event.done)
                && elapsed >= Duration::from_secs(2)
                && delta >= 2
            {
                event.eta_seconds = Some(((total - event.done) as f64 / rate).ceil() as u64);
            }
        }
        event
    }
}

/// The console samples headers and peers independently of the health pump.
/// Keep its rate baseline with that sample stream too, so a busy catch-up
/// never joins an older table to progress at a different committed height.
#[cfg(feature = "admin")]
pub(crate) struct PeerSampler(Live);

#[cfg(feature = "admin")]
impl PeerSampler {
    pub(crate) fn new(system: &NeoSystem) -> Self {
        let mut live = Live::new(system.settings().network, Instant::now());
        live.event.download = SyncProgress::of(system).snapshot().and_then(|e| e.download);
        Self(live)
    }

    pub(crate) fn sample_at(
        &mut self,
        stamp: u64,
        height: u32,
        headers: u32,
        peer_tip: u32,
        peers: usize,
    ) -> ProgressEvent {
        let now = Instant::now();
        self.0
            .observe_peers(now, height, headers, peer_tip, peers > 0);
        self.0.event.updated_at_unix = stamp;
        self.0.sample(now)
    }
}

#[derive(Debug, PartialEq)]
enum Output {
    Node,
    Stage,
    #[cfg(test)]
    Record,
}

#[derive(Debug)]
struct Monitor {
    live: Mutex<Live>,
    output: Output,
    folder: OnceLock<PathBuf>,
    file: Mutex<()>,
    file_warned: std::sync::atomic::AtomicBool,
}

/// An unattached system (for example a read-only tool) has a no-op handle.
#[derive(Clone, Debug, Default)]
pub(crate) struct SyncProgress(Option<Arc<Monitor>>);

impl SyncProgress {
    fn new(network: u32, output: Output) -> Self {
        Self(Some(Arc::new(Monitor {
            live: Mutex::new(Live::new(network, Instant::now())),
            output,
            folder: OnceLock::new(),
            file: Mutex::new(()),
            file_warned: std::sync::atomic::AtomicBool::new(false),
        })))
    }

    pub(crate) fn node(network: u32) -> Self {
        Self::new(network, Output::Node)
    }
    pub(crate) fn staging(network: u32) -> Self {
        Self::new(network, Output::Stage)
    }

    pub(crate) fn of(system: &NeoSystem) -> Self {
        system
            .get_service::<Self>()
            .ok()
            .flatten()
            .as_deref()
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn recording() -> Self {
        Self::new(0, Output::Record)
    }
    #[cfg(test)]
    pub(crate) fn events(&self) -> Vec<ProgressEvent> {
        self.0
            .as_ref()
            .map_or_else(Vec::new, |m| m.live.lock().events.clone())
    }

    pub(crate) fn snapshot(&self) -> Option<ProgressEvent> {
        let live = self.0.as_ref()?.live.lock();
        live.active.then(|| live.sample(Instant::now()))
    }

    pub(crate) fn begin(&self, kind: SyncKind, phase: Phase) {
        self.change(|s, now| {
            s.active = false;
            s.event.target_height = None;
            if phase == Phase::Resolving || kind == SyncKind::Neofs {
                s.event.download = None;
            }
            s.event.kind = kind;
            s.set(now, phase, None, 0, None);
        });
    }

    pub(crate) fn kind(&self, kind: SyncKind) {
        self.change(|s, _| s.event.kind = kind);
    }

    pub(crate) fn phase(&self, phase: Phase) {
        self.change(|s, now| {
            if s.event.phase != phase || !s.active {
                s.set(now, phase, None, 0, None);
            }
        });
    }

    pub(crate) fn target_height(&self, height: u32) {
        self.change(|s, _| s.event.target_height = Some(height));
    }

    pub(crate) fn update(&self, phase: Phase, unit: Unit, done: u64, total: Option<u64>) {
        self.change(|s, now| s.set(now, phase, Some(unit), done, total));
    }

    pub(crate) fn peers(&self, height: u32, headers: u32, peer_tip: u32, peers: Option<usize>) {
        self.change(|s, now| {
            s.observe_peers(now, height, headers, peer_tip, peers.is_some_and(|n| n > 0));
        });
    }

    /// Arm before doing work. Propagating an error from any stage marks
    /// the last observed phase failed, never complete.
    pub(crate) fn attempt(&self) -> Attempt {
        Attempt(Some(self.clone()))
    }

    fn finish(&self, outcome: Outcome) {
        self.change(|s, now| {
            if !s.active || s.event.state != State::Running {
                return;
            }
            match outcome {
                Outcome::Completed => {
                    s.set(now, Phase::Completed, None, 0, None);
                    s.event.state = State::Completed;
                }
                Outcome::Failed => s.event.state = State::Failed,
                Outcome::Stopped(height) => {
                    debug_assert_eq!(s.event.kind, SyncKind::P2p);
                    s.event.target_height = None;
                    s.set(now, Phase::Stopped, Some(Unit::Blocks), height.into(), None);
                    s.event.state = State::Stopped;
                }
            }
            s.last_log = None;
            s.last_file = None;
        });
    }

    /// Only attach a directory after the node owns its writer lock.
    pub(crate) fn attach_directory(&self, folder: Option<&Path>) {
        if let (Some(monitor), Some(folder)) = (&self.0, folder) {
            let _ = monitor.folder.set(folder.to_owned());
            monitor.write_latest();
        }
    }

    pub(crate) fn heartbeat(&self) -> Heartbeat {
        let weak = self.0.as_ref().map(Arc::downgrade);
        Heartbeat(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(monitor) = weak.as_ref().and_then(std::sync::Weak::upgrade) else {
                    break;
                };
                let progress = SyncProgress(Some(monitor));
                progress.change(|_, _| {});
            }
        }))
    }

    fn change(&self, apply: impl FnOnce(&mut Live, Instant)) {
        let Some(monitor) = &self.0 else { return };
        let (message, write) = {
            let mut s = monitor.live.lock();
            // A late metrics tick cannot resurrect a closed peer session.
            // A restart gets a new monitor, even when it reuses this store.
            if s.event.kind == SyncKind::P2p && s.event.state != State::Running {
                return;
            }
            let now = Instant::now();
            apply(&mut s, now);
            if !s.active {
                return;
            }
            // Reading an observation must never make a stalled sampler look fresh.
            s.event.updated_at_unix = neo_primitives::time_provider::unix_secs();
            #[cfg(test)]
            if monitor.output == Output::Record {
                let event = s.sample(now);
                s.events.push(event);
                return;
            }
            let live_peer = matches!(s.event.phase, Phase::Following | Phase::Connecting);
            let terminal = s.event.state != State::Running;
            let log = s.last_log.is_none_or(|last| {
                !terminal
                    && s.event.phase != Phase::Following
                    && now.duration_since(last)
                        >= Duration::from_secs(if live_peer {
                            60
                        } else if s.event.unit.is_some() {
                            5
                        } else {
                            15
                        })
            });
            let write = monitor.folder.get().is_some()
                && s.last_file.is_none_or(|last| {
                    !terminal
                        && now.duration_since(last)
                            >= Duration::from_secs(if live_peer { 10 } else { 1 })
                });
            if write {
                s.last_file = Some(now);
            }
            let message = log.then(|| {
                s.last_log = Some(now);
                s.sample(now)
            });
            (message, write)
        };
        if let Some(event) = message {
            monitor.log(&event);
        }
        if write {
            monitor.write_latest();
        }
    }
}

pub(crate) struct Heartbeat(tokio::task::JoinHandle<()>);
impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct Attempt(Option<SyncProgress>);
impl Attempt {
    pub(crate) fn complete(mut self) {
        if let Some(progress) = self.0.take() {
            progress.finish(Outcome::Completed);
        }
    }

    /// A clean P2P shutdown is neither a completed import nor a caught-up tip.
    pub(crate) fn stopped(mut self, height: u32) {
        if let Some(progress) = self.0.take() {
            progress.finish(Outcome::Stopped(height));
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(progress) = self.0.take() {
            progress.finish(Outcome::Failed);
        }
    }
}

#[cfg(test)]
mod tests;
