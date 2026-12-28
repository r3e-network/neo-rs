//! Report absolute ledger heights. Keep the hot path local even for
//! one-block writes and archives whose search pages contain one object.

use super::{Phase, SyncProgress, Unit};
use std::time::{Duration, Instant};

pub(in crate::sync) struct BlockProgress {
    progress: SyncProgress,
    target: Option<u32>,
    current: u32,
    published: u32,
    last: Option<Instant>,
}

impl BlockProgress {
    pub(in crate::sync) fn new(
        progress: SyncProgress,
        phase: Phase,
        current: u32,
        target: Option<u32>,
    ) -> Self {
        if let Some(height) = target {
            progress.target_height(height);
        }
        let replay = Self {
            progress,
            target,
            current,
            published: current,
            last: None,
        };
        replay.report(phase);
        replay
    }

    #[cfg(feature = "neofs-sync")]
    pub(in crate::sync) fn downloading(&self) {
        self.report(Phase::Downloading);
    }

    /// Call after the ledger write-back succeeded, never on decode or fetch.
    pub(in crate::sync) fn accepted(&mut self, height: u32) {
        if self.progress.0.is_some() {
            self.accepted_at(height, Instant::now());
        }
    }

    fn accepted_at(&mut self, height: u32, now: Instant) {
        if height <= self.current {
            return;
        }
        self.current = height;
        if Some(height) == self.target
            || height - self.published >= 512
            || self
                .last
                .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
        {
            self.publish();
            self.last = Some(now);
        }
    }

    fn report(&self, phase: Phase) {
        self.progress.update(
            phase,
            Unit::Blocks,
            u64::from(self.current),
            self.target.map(u64::from),
        );
    }

    fn publish(&mut self) {
        if self.current != self.published {
            self.report(Phase::Replaying);
            self.published = self.current;
        }
    }

    pub(in crate::sync) fn flushing(&mut self) {
        self.publish();
        self.progress.phase(Phase::Flushing);
    }
}

impl Drop for BlockProgress {
    fn drop(&mut self) {
        // An unknown archive tip or a failed next fetch can end a short
        // window. Publish its last accepted block without signalling success.
        self.publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::progress::SyncKind;

    #[test]
    fn block_progress_samples_by_height_or_time_and_keeps_the_flush_phase() {
        let progress = SyncProgress::recording();
        progress.begin(SyncKind::Acc, Phase::Replaying);
        let mut replay = BlockProgress::new(progress.clone(), Phase::Replaying, 100, Some(617));
        let start = Instant::now();
        replay.accepted_at(101, start);
        replay.accepted_at(102, start + Duration::from_millis(999));
        let next = start + Duration::from_secs(1);
        replay.accepted_at(103, next);
        replay.accepted_at(614, next);
        replay.accepted_at(615, next);
        replay.accepted_at(616, next);
        replay.accepted_at(617, next);
        replay.flushing();
        drop(replay);
        let events = progress.events();
        let heights: Vec<_> = events
            .iter()
            .filter(|event| event.unit == Some(Unit::Blocks))
            .map(|event| event.done)
            .collect();
        assert_eq!(heights, [100, 101, 103, 615, 617]);
        assert_eq!(events.last().unwrap().phase, Phase::Flushing);
    }

    #[test]
    fn block_progress_keeps_the_last_commit_on_early_exit() {
        let progress = SyncProgress::recording();
        progress.begin(SyncKind::Neofs, Phase::Resolving);
        let mut replay = BlockProgress::new(progress.clone(), Phase::Resolving, 100, None);
        let now = Instant::now();
        replay.accepted_at(101, now);
        replay.accepted_at(102, now);
        assert_eq!(progress.snapshot().unwrap().done, 101);
        drop(replay);
        let last = progress.snapshot().unwrap();
        assert_eq!(last.done, 102);
        assert_eq!(last.total, None);
        assert_eq!(last.phase, Phase::Replaying);
    }
}
