//! Local dBFT liveness. A quiet chain and a dead consensus worker require
//! different actions. Neither the watchdog nor its readers can authorize a vote.

use parking_lot::Mutex;
use serde::Serialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;
mod worker;

const HEARTBEAT_FRESH: Duration = Duration::from_secs(5);
const UNRESPONSIVE_AFTER: Duration = Duration::from_secs(30);
const CANCEL_GRACE: Duration = Duration::from_secs(10);
const PEER_RETRY: Duration = Duration::from_secs(30);
const RECOVERY_RETRY: Duration = Duration::from_secs(60);
const MAX_REQUESTS_AT_HEIGHT: u32 = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_RESTARTS: usize = 3;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct RecoveryStatus {
    pub(crate) enabled: bool,
    pub(crate) state: &'static str,
    pub(crate) heartbeat_age_ms: Option<u64>,
    pub(crate) height: Option<u32>,
    pub(crate) height_age_ms: Option<u64>,
    pub(crate) restarts: u64,
    pub(crate) recovery_requests: u64,
    pub(crate) peer_retries: u64,
    pub(crate) retry_in_ms: Option<u64>,
    pub(crate) last_action: Option<&'static str>,
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Stopped,
    Starting(Instant),
    Running,
    Cancelling,
    Backoff(Instant),
    Exhausted,
}

struct State {
    phase: Phase,
    beat: Option<Instant>,
    tip: Option<(u32, Instant)>,
    // Never declare an unknown peer count to be a disconnection.
    peers: Option<(usize, Instant)>,
    short_since: Option<Instant>,
    last_peer_attempt: Option<Instant>,
    stall_after: Duration,
    validating: bool,
    last_request: Option<Instant>,
    requests_at_height: u32,
    last_action: Option<&'static str>,
    recovery_requests: u64,
    peer_retries: u64,
    restarts: u64,
    restart_times: VecDeque<Instant>,
}

pub(super) struct Watchdog {
    enabled: bool,
    min_peers: usize,
    state: Mutex<State>,
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl State {
    fn stalled(&self, now: Instant) -> bool {
        self.validating
            && self
                .tip
                .is_some_and(|(_, start)| now.saturating_duration_since(start) >= self.stall_after)
    }

    fn peer_count(&self, now: Instant) -> Option<usize> {
        self.peers
            .filter(|&(_, at)| now.saturating_duration_since(at) <= HEARTBEAT_FRESH)
            .map(|(n, _)| n)
    }

    fn state(&self, now: Instant) -> &'static str {
        match self.phase {
            Phase::Stopped => "stopped",
            Phase::Starting(start) if now.saturating_duration_since(start) <= HEARTBEAT_FRESH => {
                "starting"
            }
            Phase::Starting(_) | Phase::Cancelling => "unresponsive",
            Phase::Running if !self.fresh(now) => "unresponsive",
            Phase::Running if self.peer_count(now) == Some(0) => "disconnected",
            Phase::Running if self.stalled(now) => "stalled",
            Phase::Running => "healthy",
            Phase::Backoff(_) => "backoff",
            Phase::Exhausted => "exhausted",
        }
    }

    fn fresh(&self, now: Instant) -> bool {
        matches!(self.phase, Phase::Running)
            && self
                .beat
                .and_then(|t| now.checked_duration_since(t))
                .is_some_and(|age| age <= HEARTBEAT_FRESH)
    }

    fn backoff(&mut self, now: Instant) -> Option<Duration> {
        self.restart_times
            .retain(|t| now.saturating_duration_since(*t) < RESTART_WINDOW);
        if self.restart_times.len() >= MAX_RESTARTS {
            self.phase = Phase::Exhausted;
            return None;
        }
        let delay = Duration::from_secs(2 << self.restart_times.len());
        self.phase = Phase::Backoff(now + delay);
        Some(delay)
    }
}

impl Watchdog {
    pub(super) fn new(enabled: bool, min_peers: usize) -> Self {
        Self {
            enabled,
            min_peers,
            state: Mutex::new(State {
                phase: Phase::Stopped,
                beat: None,
                tip: None,
                peers: None,
                short_since: None,
                last_peer_attempt: None,
                stall_after: Duration::from_secs(30),
                validating: false,
                last_request: None,
                requests_at_height: 0,
                last_action: None,
                recovery_requests: 0,
                peer_retries: 0,
                restarts: 0,
                restart_times: VecDeque::new(),
            }),
        }
    }

    pub(super) fn set_block_time(&self, period: Duration) {
        self.state.lock().stall_after = period.saturating_mul(3).max(Duration::from_secs(30));
    }

    pub(super) fn begin(&self, now: Instant, restart: bool) {
        let mut s = self.state.lock();
        s.phase = Phase::Starting(now);
        s.beat = None;
        s.peers = None;
        s.short_since = None;
        s.validating = false;
        // A worker restart does not reset height, retry or request budgets.
        if restart {
            s.restarts = s.restarts.saturating_add(1);
            s.restart_times.push_back(now);
            s.last_action = Some("restart_actor");
        }
    }

    pub(super) fn heartbeat(&self, height: u32, validating: bool, now: Instant) {
        let mut s = self.state.lock();
        if !matches!(s.phase, Phase::Starting(_) | Phase::Running) {
            return;
        }
        s.phase = Phase::Running;
        s.beat = Some(now);
        s.validating = validating;
        if s.tip.is_none_or(|(old, _)| old != height) {
            s.tip = Some((height, now));
            s.requests_at_height = 0;
            s.last_request = None;
        }
    }

    pub(super) fn exhausted(&self) -> bool {
        matches!(self.state.lock().phase, Phase::Exhausted)
    }

    pub(super) fn can_report_round(&self, now: Instant) -> bool {
        self.state.lock().fresh(now)
    }

    pub(super) fn snapshot(&self, now: Instant) -> RecoveryStatus {
        let s = self.state.lock();
        RecoveryStatus {
            enabled: self.enabled,
            state: s.state(now),
            heartbeat_age_ms: s
                .beat
                .and_then(|t| now.checked_duration_since(t))
                .map(millis),
            height: s.tip.map(|(h, _)| h),
            height_age_ms: s
                .tip
                .and_then(|(_, t)| now.checked_duration_since(t))
                .map(millis),
            restarts: s.restarts,
            recovery_requests: s.recovery_requests,
            peer_retries: s.peer_retries,
            retry_in_ms: if let Phase::Backoff(due) = s.phase {
                Some(millis(due.saturating_duration_since(now)))
            } else {
                None
            },
            last_action: s.last_action,
        }
    }

    // Called only after the actor rechecked the current elected seat, tip,
    // signer, local commit and shutdown state. Never renew a vote or a timer.
    pub(super) fn recovery_due(&self, now: Instant, seat: u8) -> bool {
        let mut s = self.state.lock();
        if !self.enabled
            || self.min_peers == 0
            || !s.fresh(now)
            || !s.stalled(now)
            || s.peer_count(now).is_none_or(|n| n < self.min_peers)
            || s.requests_at_height >= MAX_REQUESTS_AT_HEIGHT
            || s.last_request
                .is_some_and(|t| now.saturating_duration_since(t) < RECOVERY_RETRY)
            || s.tip.is_none_or(|(_, t)| {
                now.saturating_duration_since(t)
                    < s.stall_after
                        .saturating_add(Duration::from_secs(u64::from(seat % 7)))
            })
        {
            return false;
        }
        // Throttle failures as well as successfully enqueued requests.
        s.last_request = Some(now);
        s.requests_at_height += 1;
        true
    }

    pub(super) fn request_queued(&self) {
        let mut s = self.state.lock();
        s.last_action = Some("request_recovery");
        s.recovery_requests = s.recovery_requests.saturating_add(1);
    }

    pub(super) fn sample_peers(&self, count: Option<usize>, now: Instant) -> bool {
        let mut s = self.state.lock();
        s.peers = count.map(|n| (n, now));
        if self.min_peers == 0 || count.is_none_or(|n| n >= self.min_peers) {
            s.short_since = None;
            return false;
        }
        let since = *s.short_since.get_or_insert(now);
        if self.enabled
            && s.fresh(now)
            && now.saturating_duration_since(since) >= HEARTBEAT_FRESH
            && s.last_peer_attempt
                .is_none_or(|last| now.saturating_duration_since(last) >= PEER_RETRY)
        {
            s.last_peer_attempt = Some(now);
            return true;
        }
        false
    }

    fn begin_cancellation(&self, now: Instant) -> bool {
        let mut s = self.state.lock();
        let since = match s.phase {
            Phase::Starting(when) => when,
            Phase::Running => s.beat.unwrap_or(now),
            _ => return false,
        };
        if !self.enabled || now.saturating_duration_since(since) < UNRESPONSIVE_AFTER {
            return false;
        }
        s.phase = Phase::Cancelling;
        s.last_action = Some("stop_unresponsive");
        true
    }
}
