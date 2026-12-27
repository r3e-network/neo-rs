//! Retry hints for the read-only exchange endpoint. These records never
//! participate in admission, relay, proposal selection or block processing.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const CAPACITY: usize = 256;
const BACKOFF: Duration = Duration::from_secs(5);
type Key = (u32, [u8; 32]); // Snapshot height and hash of the full signed bytes.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Phase {
    Witness,
    Simulation,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Delay {
    phase: Phase,
    until: Instant,
}

impl Delay {
    pub(super) fn reason(self) -> &'static str {
        match self.phase {
            Phase::Witness => "preflight_witness_timeout",
            Phase::Simulation => "preflight_simulation_timeout",
        }
    }

    pub(super) fn retry_after_ms(self, now: Instant) -> u64 {
        self.until
            .saturating_duration_since(now)
            .as_nanos()
            .div_ceil(1_000_000) as u64
    }
}

#[derive(Default)]
pub(crate) struct Timeouts(Mutex<HashMap<Key, Delay>>);

impl Timeouts {
    pub(super) fn lookup(&self, key: Key, simulate: bool, now: Instant) -> Option<Delay> {
        self.0
            .lock()
            .get(&key)
            .copied()
            .filter(|item| now < item.until && (simulate || item.phase == Phase::Witness))
    }

    pub(super) fn record(&self, key: Key, phase: Phase, now: Instant) -> Delay {
        let mut items = self.0.lock();
        items.retain(|_, item| now < item.until);
        // Simultaneous trials must not keep renewing the delay. An actual
        // witness timeout also applies to a validation without a simulation.
        if let Some(item) = items.get_mut(&key) {
            if phase == Phase::Witness {
                item.phase = phase;
            }
            return *item;
        }
        if items.len() == CAPACITY
            && let Some(oldest) = items
                .iter()
                .min_by_key(|(_, item)| item.until)
                .map(|(&k, _)| k)
        {
            items.remove(&oldest);
        }
        let delay = Delay {
            phase,
            until: now + BACKOFF,
        };
        items.insert(key, delay);
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_by_signed_bytes_and_height_without_sliding_expiration() {
        let start = Instant::now();
        let cache = Timeouts::default();
        let key = (8, [9; 32]);
        let first = cache.record(key, Phase::Simulation, start);
        assert_eq!(first.retry_after_ms(start), 5000);
        assert!(cache.lookup(key, false, start).is_none());
        assert!(cache.lookup((9, key.1), true, start).is_none());
        assert!(cache.lookup((8, [10; 32]), true, start).is_none());
        let just_before = start + BACKOFF - Duration::from_nanos(1);
        let promoted = cache.record(key, Phase::Witness, just_before);
        assert_eq!(promoted.retry_after_ms(just_before), 1);
        assert_eq!(
            cache.record(key, Phase::Simulation, just_before).phase,
            Phase::Witness
        );
        assert!(cache.lookup(key, false, just_before).is_some());
        assert!(cache.lookup(key, true, start + BACKOFF).is_none());
        for i in 0..=CAPACITY {
            cache.record(
                (i as u32, [0; 32]),
                Phase::Witness,
                start + BACKOFF + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(cache.0.lock().len(), CAPACITY);
        assert!(cache.lookup((0, [0; 32]), true, start + BACKOFF).is_none());
        assert!(
            cache
                .lookup((1, [0; 32]), true, start + BACKOFF + Duration::from_secs(1))
                .is_some()
        );
    }
}
